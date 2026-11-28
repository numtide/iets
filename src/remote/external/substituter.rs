//! External substituter helpers: batched closure queries and integrity-checked
//! NAR streaming through an `iets-store-<scheme>` helper.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};
use std::{mem, slice};

use crate::config::DEFAULT_SYSTEM;
use crate::error::{Error, Result};
use crate::remote::grpc::build::RemoteNars;
use crate::remote::grpc::drvwire::PathInfo;
use crate::remote::worker::Options;
use crate::session::Session;
use crate::store::hash::{Hash, HashAlgo};
use crate::store::narinfo::NarInfo;
use crate::store::path::StorePath;

use super::client::{ExpectedNar, ExternalClient};
use super::config::{ExternalConfig, external_scheme, helper_binary_name, redact_uri};
use super::proto::{Capability, PathInfoEntry};

const MAX_QUERY_BATCH: usize = 256;
const MAX_CLOSURE_PATHS: usize = 250_000;

fn entry_hash(entry: &PathInfoEntry) -> Result<Hash> {
    if !entry.found {
        return Err(Error::Store(format!(
            "helper returned missing PathInfo for '{}'",
            entry.store_path
        )));
    }
    Hash::from_bytes(HashAlgo::Sha256, &entry.nar_hash).map_err(|e| {
        Error::Store(format!(
            "invalid nar_hash in helper PathInfo for '{}': {e}",
            entry.store_path
        ))
    })
}

/// Converts a protocol `PathInfoEntry` into a validated worker/copy `PathInfo`.
fn entry_to_path_info(entry: &PathInfoEntry) -> Result<PathInfo> {
    let path = StorePath::parse(&entry.store_path)?;
    let hash = entry_hash(entry)?;
    let mut references = Vec::with_capacity(entry.references.len());
    for raw in &entry.references {
        references.push(StorePath::parse(raw)?.to_string());
    }
    let deriver = if entry.deriver.is_empty() {
        String::new()
    } else {
        StorePath::parse(&entry.deriver)?.to_string()
    };
    Ok(PathInfo {
        path,
        deriver,
        nar_hash: hash.to_base16(),
        references,
        registration_time: 0,
        nar_size: entry.nar_size,
        ultimate: false,
        sigs: entry.sigs.clone(),
        ca: entry.ca.clone(),
    })
}

/// Converts a protocol `PathInfoEntry` into a validated `NarInfo` for `fetchClosure`.
fn entry_to_narinfo(entry: &PathInfoEntry) -> Result<NarInfo> {
    let path = StorePath::parse(&entry.store_path)?;
    let nar_hash = entry_hash(entry)?;
    let mut references = BTreeSet::new();
    let mut self_ref = false;
    for raw in &entry.references {
        let r = StorePath::parse(raw)?;
        if r == path {
            self_ref = true;
        } else {
            references.insert(r);
        }
    }
    let deriver = if entry.deriver.is_empty() {
        None
    } else {
        Some(StorePath::parse(&entry.deriver)?)
    };
    let ca = if entry.ca.is_empty() {
        None
    } else {
        Some(entry.ca.clone())
    };
    Ok(NarInfo {
        url: path.to_string(),
        compression: "none".to_string(),
        file_size: entry.nar_size,
        path,
        nar_hash,
        nar_size: entry.nar_size,
        references,
        self_ref,
        deriver,
        sigs: entry.sigs.clone(),
        ca,
    })
}

/// Bounded visited-on-enqueue BFS walker returning validated `PathInfoEntry`s.
fn walk_closure_entries(
    client: &mut ExternalClient,
    roots: &[StorePath],
) -> Result<Vec<PathInfoEntry>> {
    let mut seen: BTreeSet<StorePath> = roots.iter().cloned().collect();
    if seen.len() > MAX_CLOSURE_PATHS {
        return Err(Error::Protocol(format!(
            "closure exceeded maximum of {MAX_CLOSURE_PATHS} store paths"
        )));
    }
    let mut todo: Vec<StorePath> = seen.iter().cloned().collect();
    let mut out = Vec::new();
    while !todo.is_empty() {
        let frontier = mem::take(&mut todo);
        for chunk in frontier.chunks(MAX_QUERY_BATCH) {
            let raw: Vec<String> = chunk.iter().map(StorePath::to_string).collect();
            let entries = client.query_path_info(raw.clone())?;
            let mut by_path: HashMap<String, PathInfoEntry> = HashMap::with_capacity(entries.len());
            for entry in entries {
                if by_path.insert(entry.store_path.clone(), entry).is_some() {
                    return Err(Error::Protocol(format!(
                        "store helper '{}' returned duplicate PathInfoEntry",
                        client.info().helper_name
                    )));
                }
            }
            for key in &raw {
                let Some(entry) = by_path.remove(key).filter(|e| e.found) else {
                    return Err(Error::Store(format!(
                        "store helper '{}' has no path info for '{key}'",
                        client.info().helper_name
                    )));
                };
                for raw_ref in &entry.references {
                    let r = StorePath::parse(raw_ref)?;
                    if seen.insert(r.clone()) {
                        if seen.len() > MAX_CLOSURE_PATHS {
                            return Err(Error::Protocol(format!(
                                "store helper '{}' closure exceeded maximum of {MAX_CLOSURE_PATHS} paths",
                                client.info().helper_name
                            )));
                        }
                        todo.push(r);
                    }
                }
                out.push(entry);
            }
            if !by_path.is_empty() {
                return Err(Error::Protocol(format!(
                    "store helper '{}' returned {} unrequested PathInfoEntry items",
                    client.info().helper_name,
                    by_path.len()
                )));
            }
        }
    }
    Ok(out)
}

/// The helper's closure walk and NAR stream, for `register_from`.
impl RemoteNars for ExternalClient {
    fn closure(&mut self, roots: &[StorePath]) -> Result<HashMap<StorePath, PathInfo>> {
        let entries = walk_closure_entries(self, roots)?;
        let mut infos = HashMap::with_capacity(entries.len());
        for entry in &entries {
            let info = entry_to_path_info(entry)?;
            infos.insert(info.path.clone(), info);
        }
        Ok(infos)
    }

    fn nars(
        &mut self,
        order: &[StorePath],
        infos: &HashMap<StorePath, PathInfo>,
        on: &mut dyn FnMut(usize, &[u8]) -> io::Result<()>,
    ) -> Result<()> {
        let expected = order
            .iter()
            .map(|p| {
                let info = &infos[p];
                let nar_hash = Hash::parse_any(&info.nar_hash, Some(HashAlgo::Sha256))
                    .map_err(|e| Error::Store(format!("invalid nar_hash for '{p}': {e}")))?;
                Ok(ExpectedNar {
                    nar_hash,
                    nar_size: info.nar_size,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        self.fetch_outputs_to_nar(order, &expected, on)
    }
}

/// Refuses `IETS_OFFLINE` runs before a helper is opened or reused, as
/// `fetch::http` does for a cache.
fn not_offline(store_uri: &str) -> Result<()> {
    if Session::current().settings().offline {
        return Err(Error::Usage(format!(
            "cannot fetch from '{}': IETS_OFFLINE is set",
            redact_uri(store_uri)
        )));
    }
    Ok(())
}

fn open_substituter(cfg: &ExternalConfig) -> Result<ExternalClient> {
    let client = ExternalClient::open(cfg, &Options::default())?;
    if !client.info().has(Capability::Substitute) {
        return Err(Error::Usage(format!(
            "store helper '{}' does not advertise SUBSTITUTE capability",
            client.info().helper_name
        )));
    }
    Ok(client)
}

/// Walks `root`'s closure over one external substituter session and returns its `NarInfo`s.
pub fn walk_substituter_narinfo(cfg: &ExternalConfig, root: &StorePath) -> Result<Vec<NarInfo>> {
    not_offline(&cfg.url)?;
    let mut client = open_substituter(cfg)?;
    let entries = walk_closure_entries(&mut client, slice::from_ref(root))?;
    entries.iter().map(entry_to_narinfo).collect()
}

/// The external substituter sessions one copy keeps, so a closure's NARs come
/// over one helper per thread instead of a new helper per path. Dropping it
/// shuts them down.
#[derive(Default)]
pub struct Substituters {
    idle: Mutex<Vec<ExternalClient>>,
}

impl Substituters {
    /// Streams `info.path`'s NAR from the helper for `store_uri` into `dest`:
    /// never more than `info.nar_size` bytes, and an error unless they hash to
    /// `info.nar_hash`, as the HTTP download is checked by its reader.
    pub fn fetch_nar(&self, store_uri: &str, info: &NarInfo, dest: &mut dyn Write) -> Result<u64> {
        not_offline(store_uri)?;
        let mut client = self.take(store_uri)?;
        let expected = ExpectedNar {
            nar_hash: info.nar_hash,
            nar_size: info.nar_size,
        };
        client.fetch_outputs_to_nar(
            slice::from_ref(&info.path),
            slice::from_ref(&expected),
            &mut |_, bytes| dest.write_all(bytes),
        )?;
        // a session that failed is dropped, so the next path starts a fresh one
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(client);
        Ok(info.nar_size)
    }

    fn take(&self, store_uri: &str) -> Result<ExternalClient> {
        let kept = {
            let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
            let i = idle.iter().position(|c| c.config().url() == store_uri);
            i.map(|i| idle.swap_remove(i))
        };
        if let Some(c) = kept {
            return Ok(c);
        }
        let cfg = ExternalConfig::parse(store_uri, DEFAULT_SYSTEM, &Session::current().env)
            .ok_or_else(|| {
                let helper = helper_binary_name(external_scheme(store_uri).unwrap_or("<scheme>"));
                Error::Usage(format!(
                    "found no '{helper}' helper in PATH for '{}'",
                    redact_uri(store_uri)
                ))
            })??;
        open_substituter(&cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;

    /// A copy that cannot find the helper evaluation found names it.
    #[test]
    fn a_missing_helper_is_named() {
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        let Err(err) = Substituters::default().take("nohelper://host?token=secret") else {
            panic!("an empty PATH holds no helper");
        };
        let msg = err.to_string();
        assert!(
            msg.contains("'iets-store-nohelper") && !msg.contains("secret"),
            "{msg}"
        );
    }
}
