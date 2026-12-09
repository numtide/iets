//! Cache of store paths whose hash was already checked, used when there is
//! no daemon. One JSON file per path under `<cache root>/valid-paths/`. An
//! entry is valid as long as the path's inode, timestamps and size are
//! unchanged.

use std::fs::Metadata;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::keyed;
use crate::cachefs::{self, Shape};
use crate::store::hash::Hash;
use crate::store::path::IngestionMethod;
use crate::sys::fs::{ctime_ns, file_id, mtime_ns};

const MAX_ENTRY: u64 = 64 << 10;

pub fn dir() -> Option<PathBuf> {
    let dir = cachefs::root(None)?.join("valid-paths");
    if !cachefs::prepare(&dir, Shape::Objects, false) {
        return None;
    }
    cachefs::maybe_sweep(&dir, Shape::Objects, false);
    Some(dir)
}

fn entry(path: &Path, md: &Metadata, method: IngestionMethod, hash: &Hash) -> Option<Value> {
    let method = match method {
        IngestionMethod::Flat => "flat",
        IngestionMethod::Recursive => "recursive",
        IngestionMethod::Text => "text",
    };
    Some(json!({
        "path": path.to_str()?,
        "method": method,
        "hash": hash.to_sri(),
        "ino": file_id(path, md).1,
        "size": md.len(),
        "ctime": ctime_ns(path, md),
        "mtime": mtime_ns(md),
    }))
}

/// Whether `path` was already checked against `hash` and is unchanged.
pub fn contains(
    dir: &Path,
    path: &Path,
    md: &Metadata,
    method: IngestionMethod,
    hash: &Hash,
) -> bool {
    let found = || {
        let want = entry(path, md, method, hash)?;
        let key = want["path"].as_str()?;
        let (f, entry_md, bytes) = keyed::read(dir, &keyed::file_name(key), MAX_ENTRY)?;
        let have: Value = serde_json::from_slice(&bytes).ok()?;
        // a newer iets may have written fields this one does not know
        let same = want
            .as_object()?
            .iter()
            .all(|(k, v)| have.get(k) == Some(v));
        same.then(|| cachefs::touch_open(&f, entry_md.modified().ok()))
    };
    found().is_some()
}

pub fn insert(dir: &Path, path: &Path, md: &Metadata, method: IngestionMethod, hash: &Hash) {
    if let Some(entry) = entry(path, md, method, hash)
        && let Some(key) = entry["path"].as_str()
    {
        keyed::write(dir, &keyed::file_name(key), &[entry.to_string().as_bytes()]);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::store::hash::{HashAlgo, hash_bytes};

    #[test]
    fn an_entry_with_fields_this_version_does_not_know_still_matches() {
        let d = tempdir().unwrap();
        let path = d.path().join("file");
        fs::write(&path, "x").unwrap();
        let md = fs::symlink_metadata(&path).unwrap();
        let hash = hash_bytes(HashAlgo::Sha256, b"x");
        let other = hash_bytes(HashAlgo::Sha256, b"y");
        let flat = IngestionMethod::Flat;
        let mut entry = entry(&path, &md, flat, &hash).unwrap();
        entry["added-later"] = json!(1);
        let name = keyed::file_name(path.to_str().unwrap());
        keyed::write(d.path(), &name, &[entry.to_string().as_bytes()]);

        assert!(contains(d.path(), &path, &md, flat, &hash));
        assert!(!contains(d.path(), &path, &md, flat, &other));
        assert!(!contains(
            d.path(),
            &path,
            &md,
            IngestionMethod::Recursive,
            &hash
        ));
    }
}
