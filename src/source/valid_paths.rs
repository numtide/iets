//! Cache of store paths whose hash was already checked, used when there is
//! no daemon. One JSON file per path under `<cache root>/valid-paths/`. An
//! entry is valid as long as the path's inode, timestamps and size are
//! unchanged.

use std::fs::Metadata;
use std::path::Path;

use serde_json::{Value, json};

use super::keyed::{self, Layer};
use crate::cachefs::{self, Shape};
use crate::store::hash::Hash;
use crate::store::path::IngestionMethod;
use crate::sys::fs::{ctime_ns, file_id, mtime_ns};

const MAX_ENTRY: u64 = 64 << 10;

/// The `valid-paths/` this run reads (`keyed::layers`). Only the primary
/// this run writes is prepared and swept: a read-only one is read as it
/// stands, and the base is never written.
pub fn layers() -> Vec<Layer> {
    let primary = cachefs::root(None).map(|r| r.join("valid-paths"));
    let mut layers = keyed::layers(primary.as_deref(), "valid-paths");
    if let Some(first) = layers.first().filter(|l| l.writable) {
        if cachefs::prepare(&first.dir, Shape::Objects, false) {
            cachefs::maybe_sweep(&first.dir, Shape::Objects, false);
        } else {
            layers.remove(0);
        }
    }
    layers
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

/// Whether `path` was already checked against `hash` and is unchanged, in
/// any of `layers`.
pub fn contains(
    layers: &[Layer],
    path: &Path,
    md: &Metadata,
    method: IngestionMethod,
    hash: &Hash,
) -> bool {
    let Some(want) = entry(path, md, method, hash) else {
        return false;
    };
    layers.iter().any(|layer| found_in(layer, &want))
}

fn found_in(layer: &Layer, want: &Value) -> bool {
    let found = || {
        let key = want["path"].as_str()?;
        let name = keyed::file_name(key);
        let (f, entry_md, bytes) = keyed::read(&layer.dir, &name, MAX_ENTRY, layer.trusted)?;
        let have: Value = serde_json::from_slice(&bytes).ok()?;
        // a newer iets may have written fields this one does not know
        let same = want
            .as_object()?
            .iter()
            .all(|(k, v)| have.get(k) == Some(v));
        // the sweep goes by when an entry was last used; the base is never touched
        same.then(|| {
            if layer.writable {
                cachefs::touch_open(&f, entry_md.modified().ok());
            }
        })
    };
    found().is_some()
}

/// Records `path` in the layer this run writes, if any.
pub fn insert(layers: &[Layer], path: &Path, md: &Metadata, method: IngestionMethod, hash: &Hash) {
    if let Some(layer) = layers.iter().find(|l| l.writable)
        && let Some(entry) = entry(path, md, method, hash)
        && let Some(key) = entry["path"].as_str()
    {
        keyed::write(
            &layer.dir,
            &keyed::file_name(key),
            &[entry.to_string().as_bytes()],
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::session::Session;
    use crate::store::hash::{HashAlgo, hash_bytes};

    fn only(dir: &Path) -> Vec<Layer> {
        let dir = dir.to_path_buf();
        vec![Layer {
            dir,
            trusted: true,
            writable: true,
        }]
    }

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

        let layers = only(d.path());
        assert!(contains(&layers, &path, &md, flat, &hash));
        assert!(!contains(&layers, &path, &md, flat, &other));
        let recursive = IngestionMethod::Recursive;
        assert!(!contains(&layers, &path, &md, recursive, &hash));
    }

    /// A path the base checked is not hashed again, and a read-only run
    /// neither prepares its own `valid-paths/` nor records anything.
    #[test]
    fn the_base_answers_and_a_read_only_run_records_nothing() {
        let (d, cache, base) = (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
        let (checked, other) = (d.path().join("checked"), d.path().join("other"));
        fs::write(&checked, "x").unwrap();
        fs::write(&other, "x").unwrap();
        let md = |p: &Path| fs::symlink_metadata(p).unwrap();
        let hash = hash_bytes(HashAlgo::Sha256, b"x");
        let flat = IngestionMethod::Flat;
        // as the run that made the base recorded it
        let base_dir = base.path().join("valid-paths");
        insert(&only(&base_dir), &checked, &md(&checked), flat, &hash);

        let s = Session::new();
        s.set_cache_dir(cache.path().to_str().unwrap());
        s.set_cache_base_dir(base.path().to_str().unwrap());
        s.set_cache_read_only();
        let _entered = s.enter();
        let layers = layers();
        assert!(contains(&layers, &checked, &md(&checked), flat, &hash));
        assert!(!contains(&layers, &other, &md(&other), flat, &hash));
        insert(&layers, &other, &md(&other), flat, &hash);
        let primary = cache.path().join("valid-paths");
        assert!(!primary.exists(), "a read-only run wrote its cache");
        let name = keyed::file_name(other.to_str().unwrap());
        assert!(!base_dir.join(name).exists(), "the base was written");
    }

    /// A writable `--cache-dir` that is the base's root, however spelled, is
    /// the base: its `valid-paths/` is not made there before it exists.
    #[test]
    fn a_cache_dir_that_is_the_base_makes_nothing_there() {
        let base = tempdir().unwrap();
        fs::create_dir(base.path().join("sub")).unwrap();
        let s = Session::new();
        s.set_cache_dir(base.path().join("sub/..").to_str().unwrap());
        s.set_cache_base_dir(base.path().to_str().unwrap());
        let _entered = s.enter();
        assert!(layers().iter().all(|l| !l.writable));
        assert!(!base.path().join("valid-paths").exists());
    }
}
