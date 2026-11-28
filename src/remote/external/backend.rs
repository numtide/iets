//! `ExternalBackend`: adapts `ExternalClient` to the dispatcher's `Backend` trait.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::slice;
use std::time::{Duration, Instant};

use crate::build::backend::{self, Backend, Batch, Phase, Status, add_roots, link_targets, local};
use crate::error::{Error, Result};
use crate::log::{
    ACT_BUILDS, ACT_COPY_PATH, ACT_REALISE, ACT_UNKNOWN, Activity, LVL_ERROR, LVL_INFO,
    LVL_TALKATIVE, RES_PROGRESS,
};
use crate::remote::copy::Copying;
use crate::remote::event::Event;
use crate::remote::grpc::build::{register_from, static_outputs};
use crate::remote::plan::{Object, Plan};
use crate::remote::worker::{Connection, Options};
use crate::store::drv::Derivation;
use crate::store::hash::{Hash, HashAlgo};
use crate::store::path::StorePath;

use super::client::{BuildCallbacks, ExpectedNar, ExternalClient};
use super::config::ExternalConfig;
use super::proto::Capability;

/// Build backend backed by an external `iets-store-<scheme>` helper process.
pub struct ExternalBackend {
    client: ExternalClient,
    options: Options,
    timings: backend::Timings,
    drvs: BTreeMap<StorePath, Derivation>,
    /// Per submitted drv, the outputs its job asked for: empty for every one.
    asked: HashMap<String, Vec<String>>,
    reported_outputs: HashMap<String, BTreeMap<String, String>>,
    built_drvs: usize,
}

impl ExternalBackend {
    pub fn open(cfg: &ExternalConfig, options: &Options) -> Result<ExternalBackend> {
        let client = ExternalClient::open(cfg, options)?;
        let trusted = client.info().trusted;
        Ok(ExternalBackend {
            client,
            options: options.clone(),
            timings: backend::Timings {
                trusted: Some(trusted),
                ..backend::Timings::default()
            },
            drvs: BTreeMap::new(),
            asked: HashMap::new(),
            reported_outputs: HashMap::new(),
            built_drvs: 0,
        })
    }

    /// Streams the helper's stored build log for `path` (`.drv` or output
    /// store path). `Ok(false)` when it has none.
    pub fn build_log(
        &mut self,
        path: &str,
        on_chunk: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<bool> {
        self.client.get_build_log(path, on_chunk)
    }
}

impl ExternalBackend {
    /// `drv`'s outputs: what the helper reported, and the static path of any
    /// declared output it did not report, so a partial report misses none.
    /// An output with neither is unknown (`None`) unless its job asked for it,
    /// as a floating one the helper did not build has no path yet.
    fn reported_or_static(&self, drv: &str) -> Result<BTreeMap<String, Option<String>>> {
        let (Some(reported), Some(asked)) = (self.reported_outputs.get(drv), self.asked.get(drv))
        else {
            return static_outputs(&self.drvs, drv);
        };
        let d = self
            .drvs
            .get(&StorePath::parse(drv)?)
            .ok_or_else(|| Error::Plan(format!("'{drv}' is not in the batch's closure")))?;
        let mut out = BTreeMap::new();
        for (name, o) in &d.outputs {
            let path = match reported.get(name) {
                Some(p) => Some(p.clone()),
                None => o.path(&d.name, name)?.map(|p| p.to_string()),
            };
            if path.is_none() && (asked.is_empty() || asked.contains(name)) {
                return Err(Error::Plan(format!(
                    "'{drv}': the helper reported no path for output '{name}', \
                     which has no statically known one"
                )));
            }
            out.insert(name.clone(), path);
        }
        Ok(out)
    }
}

/// The base names of the paths a helper reported valid.
fn valid_names(raw: Vec<String>) -> Result<HashSet<String>> {
    raw.iter()
        .map(|p| Ok(StorePath::parse(p)?.base_name().to_string()))
        .collect()
}

fn validate_reported_outputs(
    drvs: &BTreeMap<StorePath, Derivation>,
    drv_path: &str,
    outs: &BTreeMap<String, String>,
) -> Result<()> {
    let sp = StorePath::parse(drv_path)?;
    let Some(drv) = drvs.get(&sp) else {
        return Ok(());
    };
    for (name, raw_path) in outs {
        let reported = StorePath::parse(raw_path)?;
        let Some(decl) = drv.outputs.get(name) else {
            return Err(Error::Store(format!(
                "helper reported undeclared output '{name}' for '{drv_path}'"
            )));
        };
        if let Some(expected) = decl.path(&drv.name, name)?
            && reported != expected
        {
            return Err(Error::Store(format!(
                "helper reported output '{name}' = '{reported}' for '{drv_path}', expected '{expected}'"
            )));
        }
    }
    Ok(())
}

impl Backend for ExternalBackend {
    fn query_valid(
        &mut self,
        paths: &[&StorePath],
        _on_event: &mut dyn FnMut(Event),
    ) -> Result<HashSet<String>> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let full: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        self.timings.query_paths += full.len();
        let t0 = Instant::now();
        let resp = self.client.query_missing(full, false)?;
        self.timings.query += t0.elapsed();
        valid_names(resp.valid_paths)
    }

    fn substitute(&mut self, paths: &[StorePath], _on_event: &mut dyn FnMut(Event)) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        if !self.client.info().has(Capability::Substitute) {
            return Err(Error::Usage(format!(
                "store helper '{}' does not advertise SUBSTITUTE capability",
                self.client.info().helper_name
            )));
        }
        self.timings.substitute_paths += paths.len();
        let t0 = Instant::now();
        let url = self.client.config().redacted_url();
        let what = format!("substituting {} paths on '{url}'", paths.len());
        let _act = Activity::new(LVL_TALKATIVE, ACT_UNKNOWN, &what, vec![]);
        let full: Vec<String> = paths.iter().map(StorePath::to_string).collect();
        let resp = self.client.query_missing(full, true)?;
        self.timings.substitute += t0.elapsed();
        let valid = valid_names(resp.valid_paths)?;
        for p in paths {
            if !valid.contains(p.base_name()) {
                return Err(Error::Store(format!(
                    "'{p}' is not valid after substitution on '{}'",
                    self.client.config().redacted_url()
                )));
            }
        }
        Ok(())
    }

    fn add_objects(
        &mut self,
        objects: &[&Object],
        _on_event: &mut dyn FnMut(Event),
    ) -> Result<u64> {
        if objects.is_empty() {
            return Ok(0);
        }
        let t0 = Instant::now();
        let url = self.client.config().redacted_url();
        let _copying = Copying::new(objects.len(), "local", &url);
        let bytes = self.client.upload_objects(objects)?;
        self.timings.add += t0.elapsed();
        self.timings.add_paths += objects.len();
        self.timings.add_bytes += bytes;
        Ok(bytes)
    }

    fn submit(
        &mut self,
        batch: &Batch<'_>,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<HashMap<String, Status>> {
        // the jobs' own, to check their outputs: the helper reads its store
        let drvs = (batch.drvs)(false)?;
        for d in &drvs {
            if let Entry::Vacant(e) = self.drvs.entry(d.path.clone()) {
                e.insert(Derivation::parse(
                    &d.aterm,
                    Derivation::name_from_path(&d.path)?,
                )?);
            }
        }
        for job in batch.jobs {
            let drv = job.drv.to_string();
            self.reported_outputs.remove(&drv);
            self.asked.insert(drv, job.outputs.clone());
        }
        let t0 = Instant::now();
        let _realise = Activity::new(LVL_ERROR, ACT_REALISE, "", vec![]);
        let builds = Activity::new(LVL_ERROR, ACT_BUILDS, "", vec![]);
        let mut on_progress = |done: u64, expected: u64, running: u64, failed: u64| {
            builds.result(
                RES_PROGRESS,
                vec![done.into(), expected.into(), running.into(), failed.into()],
            );
        };
        let mut cb = BuildCallbacks {
            on_event,
            on_progress: &mut on_progress,
        };
        let built = self
            .client
            .build_batch(batch.jobs, &self.options, &mut cb)?;
        let statuses = built.statuses;
        for (drv_path, outs) in built.outputs {
            validate_reported_outputs(&self.drvs, &drv_path, &outs)?;
            self.reported_outputs.insert(drv_path, outs);
        }
        self.built_drvs += statuses.len();
        self.timings.build += t0.elapsed();
        Ok(statuses)
    }

    fn outputs(
        &mut self,
        drv: &str,
        _on_event: &mut dyn FnMut(Event),
    ) -> Result<BTreeMap<String, Option<String>>> {
        let t0 = Instant::now();
        let out = self.reported_or_static(drv);
        self.timings.outputs += t0.elapsed();
        out
    }

    fn fetch(&mut self, store_path: &str, dir: &Path) -> Result<()> {
        let t0 = Instant::now();
        let what = format!(
            "copying path '{store_path}' from '{}'",
            self.client.config().redacted_url()
        );
        let _act = Activity::new(LVL_INFO, ACT_COPY_PATH, &what, vec![store_path.into()]);
        let sp = StorePath::parse(store_path)?;
        let entries = self.client.query_path_info(vec![sp.to_string()])?;
        let entry = entries
            .into_iter()
            .find(|e| e.found && e.store_path == store_path)
            .ok_or_else(|| {
                Error::Store(format!(
                    "store helper '{}' has no path info for '{store_path}'",
                    self.client.info().helper_name
                ))
            })?;
        let nar_hash = Hash::from_bytes(HashAlgo::Sha256, &entry.nar_hash)
            .map_err(|err| Error::Store(format!("invalid nar_hash for '{sp}': {err}")))?;
        let expected = ExpectedNar {
            nar_hash,
            nar_size: entry.nar_size,
        };
        self.client.fetch_outputs_into_dir(
            slice::from_ref(&sp),
            dir,
            slice::from_ref(&expected),
        )?;
        self.timings.fetch += t0.elapsed();
        self.timings.fetched += 1;
        Ok(())
    }

    fn add_root(&mut self, store_path: &str, link: &Path) -> Result<()> {
        self.out_links(&[(store_path.to_string(), Some(link.to_owned()))])
    }

    fn out_links(&mut self, links: &[(String, Option<PathBuf>)]) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let t0 = Instant::now();
        self.timings.links += links.len();
        let paths = link_targets(links)?;
        let mut conn = Connection::open(&local(), &mut |_| {})?;
        let hint = format!(
            "the local daemon checks the signatures '{}' reports for its paths, as \
             `nix copy --from` does, so add the public key that signs them to \
             `trusted-public-keys` in nix.conf, or use --no-link.",
            self.client.config().redacted_url()
        );
        self.timings.link_copied +=
            register_from(&hint, &mut self.client, &paths, &mut conn, &mut |_| {})?;
        let res = add_roots(&mut conn, links);
        self.timings.link += t0.elapsed();
        res
    }

    fn note_connect(&mut self, d: Duration) {
        self.timings.connect = d;
    }

    fn note_upload(&mut self, p: Phase) {
        self.timings.note_upload(p);
    }

    fn report(&self, plan: &Plan, plan_time: Duration) -> String {
        let built = format!("{} drvs, ", self.built_drvs);
        format!(
            "{}
helper: {} ({})",
            self.timings
                .report(plan, plan_time, "helper", "store", &built),
            self.client.info().helper_name,
            self.client.config().redacted_url()
        )
    }
}
