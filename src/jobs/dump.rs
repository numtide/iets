//! `--dump-sources`: the JSON manifest of the source origins an `eval-jobs`
//! run evaluated. In a worker pool each worker writes its table into a
//! private directory of the collector's, which merges them into one.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, str};

use serde_json::{Value, json};

use crate::error::{self, Error};
use crate::store::hash::{Hash, HashAlgo, Hasher, base64_encode};
use crate::store::nar::dump_string;
use crate::store::path::StorePath;
use crate::store::source::{SourceKind, SourceOrigin, Src};
use crate::sys::{OsStrExt, tmp};
use crate::trace::wire;

type Origins = HashMap<StorePath, SourceOrigin>;

fn utf8(bytes: &[u8]) -> error::Result<&str> {
    str::from_utf8(bytes).map_err(|_| {
        let shown = String::from_utf8_lossy(bytes);
        Error::Unsupported(format!("non-UTF-8 source path in manifest: {shown}"))
    })
}

/// Whether the manifest keeps `new` over `old`, two workers' origins for one
/// store path: one with NAR metadata, then the least by its fields, its
/// filter's members last, so the merge does not depend on which handoff is
/// read first. A worker hands over one origin per path, the last it recorded
/// (`KnownPaths::add_copy`), so identical sources at two places can still
/// name the path differently in a single process.
fn prefer(new: &SourceOrigin, old: &SourceOrigin) -> bool {
    fn key(o: &SourceOrigin) -> (bool, u8, &[u8], &[u8], Option<usize>) {
        let (kind, id) = match &o.at.src {
            Src::Fs { root, .. } => (0, root.as_os_str().as_bytes()),
            Src::Spool { name, .. } => (1, name.as_bytes()),
            // the store path names the text, so both are the same bytes
            Src::Mem(_) => (2, &[][..]),
        };
        let filtered = filter(o).map(HashSet::len);
        (o.nar.is_none(), kind, id, &o.at.rel, filtered)
    }
    fn sorted(s: &HashSet<PathBuf>) -> Vec<&PathBuf> {
        let mut v: Vec<&PathBuf> = s.iter().collect();
        v.sort_unstable();
        v
    }
    fn filter(o: &SourceOrigin) -> Option<&HashSet<PathBuf>> {
        match &o.at.src {
            Src::Fs { accepted, .. } | Src::Spool { accepted, .. } => accepted.as_deref(),
            Src::Mem(_) => None,
        }
    }
    match key(new).cmp(&key(old)) {
        Ordering::Equal => match (filter(new), filter(old)) {
            // the common case, one origin in every worker, sorts nothing
            (Some(a), Some(b)) if a != b => sorted(a) < sorted(b),
            _ => false,
        },
        order => order.is_lt(),
    }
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

/// Writes one worker's source table into the collector's handoff `dir`,
/// each filter `pruned` first: shared in memory, it is not in the file.
pub fn write_worker_sources(dir: &Path, origins: &Origins) -> error::Result<()> {
    let origins: Origins = (origins.iter())
        .map(|(p, o)| (p.clone(), pruned(o)))
        .collect();
    let write = || {
        let mut f = tempfile::NamedTempFile::new_in(dir)?;
        f.write_all(&wire::encode_sources(&origins))?;
        f.keep().map(drop).map_err(|e| e.error)
    };
    write().map_err(|e| Error::io(format!("writing sources into '{}'", dir.display()), e))
}

/// The tables all `workers` wrote into `dir`, merged by `prefer`.
pub fn merge_worker_sources(dir: &Path, workers: usize) -> error::Result<Origins> {
    let files = fs::read_dir(dir)
        .and_then(|d| d.map(|e| Ok(e?.path())).collect::<io::Result<Vec<_>>>())
        .map_err(|e| Error::io(format!("reading handoff directory '{}'", dir.display()), e))?;
    if files.len() != workers {
        return Err(Error::Protocol(format!(
            "cannot write --dump-sources manifest: expected {workers} worker handoff files, found {}",
            files.len()
        )));
    }
    let mut merged = Origins::new();
    for path in files {
        let bytes = fs::read(&path)
            .map_err(|e| Error::io(format!("reading handoff file '{}'", path.display()), e))?;
        let origins = wire::decode_sources(&bytes).ok_or_else(|| {
            let shown = path.display();
            Error::Protocol(format!("corrupt worker source handoff file '{shown}'"))
        })?;
        for (sp, origin) in origins {
            if merged.get(&sp).is_none_or(|old| prefer(&origin, old)) {
                merged.insert(sp, origin);
            }
        }
    }
    Ok(merged)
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

    #[test]
    fn worker_handoff_roundtrips_and_merges_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let h = Hash::from_bytes(HashAlgo::Sha256, &[3u8; 32]).unwrap();
        let sp = sample_sp("shared");
        let at = |root: &str| SourceOrigin::tree(SrcPath::fs(root, None), h, 10);
        write_worker_sources(dir.path(), &Origins::from([(sp.clone(), at("/z/path"))])).unwrap();
        write_worker_sources(dir.path(), &Origins::from([(sp.clone(), at("/a/path"))])).unwrap();

        let merged = merge_worker_sources(dir.path(), 2).unwrap();
        let Src::Fs { root, .. } = &merged[&sp].at.src else {
            panic!("expected fs origin");
        };
        assert_eq!(root, Path::new("/a/path"));
        assert!(merge_worker_sources(dir.path(), 3).is_err());
    }

    /// A worker hands over only the filter members below each origin.
    #[test]
    fn the_handoff_keeps_only_the_filter_below_each_origin() {
        let dir = tempfile::tempdir().unwrap();
        let h = Hash::from_bytes(HashAlgo::Sha256, &[5u8; 32]).unwrap();
        let set: HashSet<PathBuf> = ["/repo/pkg/a.nix", "/repo/other.nix"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let at = SrcPath::fs("/repo", Some(Arc::new(set))).join(b"pkg");
        let sp = sample_sp("pkg");
        let origins = Origins::from([(sp.clone(), SourceOrigin::tree(at, h, 10))]);
        write_worker_sources(dir.path(), &origins).unwrap();

        let merged = merge_worker_sources(dir.path(), 1).unwrap();
        let Src::Fs {
            accepted: Some(a), ..
        } = &merged[&sp].at.src
        else {
            panic!("expected a filtered fs origin");
        };
        assert_eq!(**a, HashSet::from([PathBuf::from("/repo/pkg/a.nix")]));
    }

    /// Origins that differ only in their filter merge to the same one, in
    /// whichever order the handoffs are read.
    #[test]
    fn a_tie_is_broken_by_the_filter() {
        let h = Hash::from_bytes(HashAlgo::Sha256, &[3u8; 32]).unwrap();
        let filtered = |members: &[&str]| {
            let set: HashSet<PathBuf> = members.iter().map(PathBuf::from).collect();
            SourceOrigin::tree(SrcPath::fs("/a", Some(Arc::new(set))), h, 10)
        };
        let origins = [
            SourceOrigin::tree(SrcPath::fs("/a", None), h, 10),
            filtered(&[]),
            filtered(&["/a/x"]),
            filtered(&["/a/y"]),
        ];
        for (i, a) in origins.iter().enumerate() {
            for (j, b) in origins.iter().enumerate() {
                assert_eq!(prefer(a, b), i < j, "{i} over {j}");
            }
        }
    }
}
