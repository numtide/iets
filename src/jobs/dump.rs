//! `--dump-sources`: the JSON manifest of the source origins an `eval-jobs`
//! run evaluated. A worker pool's tables reach the collector with the rest
//! of each worker's trace (`jobs::trace_handoff`).

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::{fs, str};

use serde_json::{Value, json};

use crate::error::{self, Error};
use crate::store::hash::{Hash, HashAlgo, Hasher, base64_encode};
use crate::store::nar::dump_string;
use crate::store::path::StorePath;
use crate::store::source::{SourceKind, SourceOrigin, Src};
use crate::sys::{OsStrExt, tmp};

type Origins = HashMap<StorePath, SourceOrigin>;

fn utf8(bytes: &[u8]) -> error::Result<&str> {
    str::from_utf8(bytes).map_err(|_| {
        let shown = String::from_utf8_lossy(bytes);
        Error::Unsupported(format!("non-UTF-8 source path in manifest: {shown}"))
    })
}

/// `o` with its filter cut to the members below its own path, the only ones
/// the manifest names: a git tree's filter holds every tracked file of the
/// checkout, and each source copied out of it shares that set.
fn pruned(o: &SourceOrigin) -> SourceOrigin {
    // a filter's members are paths on disk, or under `/` in a spool entry
    let below = match &o.at.src {
        Src::Fs { root, .. } => root.join(OsStr::from_bytes(&o.at.rel)),
        Src::Spool { .. } => Path::new("/").join(OsStr::from_bytes(&o.at.rel)),
        Src::Mem(_) => return o.clone(),
    };
    let mut o = o.clone();
    if let Src::Fs {
        accepted: Some(a), ..
    }
    | Src::Spool {
        accepted: Some(a), ..
    } = &mut o.at.src
    {
        *a = Arc::new(
            a.iter()
                .filter(|p| p.starts_with(&below))
                .cloned()
                .collect(),
        );
    }
    o
}

/// `o`'s NAR hash and size; a `toFile` text is recorded without them, and
/// its NAR is the one regular file of its bytes.
fn nar_of(o: &SourceOrigin) -> Option<(Hash, u64)> {
    let Src::Mem(bytes) = &o.at.src else {
        return o.nar;
    };
    o.nar.or_else(|| {
        let mut h = Hasher::new(HashAlgo::Sha256);
        dump_string(bytes, &mut h).ok()?;
        let size = h.bytes_written();
        Some((h.finish(), size))
    })
}

/// The manifest entry of one origin.
fn entry(o: &SourceOrigin) -> error::Result<Value> {
    let o = &pruned(o);
    let mut e = match &o.kind {
        SourceKind::Source => json!({ "kind": "source" }),
        SourceKind::Flat { hash } => json!({ "kind": "flat", "flatHash": hash.to_sri() }),
        SourceKind::Text { references } => {
            let refs: Vec<String> = references.iter().map(ToString::to_string).collect();
            json!({ "kind": "text", "references": refs })
        }
    };
    if let Some((nar_hash, nar_size)) = nar_of(o) {
        e["narHash"] = json!(nar_hash.to_sri());
        e["narSize"] = json!(nar_size);
    }
    let (mut origin, filter) = match &o.at.src {
        Src::Fs { root, accepted } => (
            json!({ "type": "fs", "root": utf8(root.as_os_str().as_bytes())? }),
            accepted.as_deref(),
        ),
        Src::Spool { name, accepted } => (
            json!({ "type": "input-store", "entry": name }),
            accepted.as_deref(),
        ),
        Src::Mem(bytes) => (
            json!({ "type": "mem", "bytesBase64": base64_encode(bytes) }),
            None,
        ),
    };
    if !o.at.rel.is_empty() {
        origin["rel"] = json!(utf8(&o.at.rel)?);
    }
    if let Some(accepted) = filter {
        let mut kept = (accepted.iter())
            .map(|p| utf8(p.as_os_str().as_bytes()))
            .collect::<error::Result<Vec<_>>>()?;
        kept.sort_unstable();
        origin["accepted"] = json!(kept);
    }
    e["origin"] = origin;
    Ok(e)
}

/// Writes the manifest of `origins` to `path`, ordered by store path.
pub fn write_sources_manifest(path: &Path, origins: &Origins) -> error::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| Error::io(format!("cannot create '{}'", parent.display()), e))?;
    }
    let entries = (origins.iter())
        .map(|(sp, o)| Ok((sp.to_string(), entry(o)?)))
        .collect::<error::Result<BTreeMap<_, _>>>()?;
    tmp::replace(path, |f| {
        serde_json::to_writer_pretty(&mut *f, &entries)?;
        f.write_all(b"\n")
    })
    .map_err(|e| Error::io(format!("writing '{}'", path.display()), e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashSet};
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::store::hash::{Hash, HashAlgo, hash_bytes};
    use crate::store::source::SrcPath;

    fn sample_sp(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("00000000000000000000000000000000-{name}")).unwrap()
    }

    #[test]
    fn manifest_encodes_fs_spool_and_mem_origins() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("sub/sources.json");
        let h = Hash::from_bytes(HashAlgo::Sha256, &[7u8; 32]).unwrap();
        let accepted: HashSet<PathBuf> = ["/repo/pkg/b.nix", "/repo/pkg/a.nix", "/repo/other.nix"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let fs_src = SrcPath::fs("/repo", Some(Arc::new(accepted))).join(b"pkg");
        let flat = SourceOrigin::flat(SrcPath::spool("abc-file", b"data.bin"), h, h, 45);
        let refs = BTreeSet::from([sample_sp("fs-src")]);
        let origins = Origins::from([
            (sample_sp("fs-src"), SourceOrigin::tree(fs_src, h, 123)),
            (sample_sp("flat-file"), flat),
            (
                sample_sp("inline-text"),
                SourceOrigin::text(b"hello".to_vec(), refs),
            ),
        ]);

        write_sources_manifest(&out, &origins).unwrap();
        let parsed: Value = serde_json::from_slice(&fs::read(&out).unwrap()).unwrap();
        let sri = h.to_sri();
        let mut text_nar = Vec::new();
        dump_string(b"hello", &mut text_nar).unwrap();
        let text_nar_hash = hash_bytes(HashAlgo::Sha256, &text_nar).to_sri();
        let expected = json!({
            sample_sp("fs-src").to_string(): {
                "kind": "source", "narHash": sri, "narSize": 123,
                "origin": {
                    "type": "fs", "root": "/repo", "rel": "pkg",
                    "accepted": ["/repo/pkg/a.nix", "/repo/pkg/b.nix"],
                },
            },
            sample_sp("flat-file").to_string(): {
                "kind": "flat", "flatHash": sri, "narHash": sri, "narSize": 45,
                "origin": { "type": "input-store", "entry": "abc-file", "rel": "data.bin" },
            },
            sample_sp("inline-text").to_string(): {
                "kind": "text", "references": [sample_sp("fs-src").to_string()],
                "narHash": text_nar_hash, "narSize": text_nar.len(),
                "origin": { "type": "mem", "bytesBase64": "aGVsbG8=" },
            },
        });
        assert_eq!(parsed, expected);
    }
}
