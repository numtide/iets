//! Outputs copied from a builder with a store of its own.
//!
//! An entry in `<cache root>/outputs` (`crate::cachefs`) is a directory
//! with the output and `refs`, one referenced base name per line. `refs`
//! is written last, so an entry that has it is whole.
//!
//! Entries cannot be verified: the path of an input-addressed output
//! comes from its derivation. They are trusted as far as the builder.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, io};

use crate::cachefs::{self, Shape};
use crate::error::{Error, Result};
use crate::store::path::StorePath;
use crate::trace;

const REFS: &str = "refs";

#[derive(Debug, PartialEq, Eq)]
pub struct Pulled {
    /// The output on disk: a file, a directory or a symlink.
    pub root: PathBuf,
    /// Its references, as the builder registered them.
    pub references: BTreeSet<StorePath>,
}

/// The store's directories, primary first, each with whether this run may
/// write and touch it and whether what it holds is taken as it is:
/// `<cache-dir>/outputs`, then the trusted, read-only `<cache-base-dir>/outputs`.
/// A directory both name is the base alone. A primary read as it stands under
/// `--cache-read-only` is checked as `cachefs::Layered` checks one.
fn layers() -> impl Iterator<Item = (PathBuf, bool, bool)> {
    let base = cachefs::base_root().map(|b| b.join("outputs"));
    let writable = !cachefs::is_read_only();
    let primary = (cachefs::root(None).map(|r| r.join("outputs")))
        .filter(|p| !base.as_deref().is_some_and(|b| cachefs::same_store(p, b)))
        .filter(|p| writable || cachefs::prepare_readonly(p, Shape::Dirs, false));
    (primary.map(|p| (p, writable, writable)).into_iter()).chain(base.map(|b| (b, false, true)))
}

fn find(out: &StorePath) -> Option<Pulled> {
    layers().find_map(|(root, writable, trusted)| read(&entry(&root, out), out, writable, trusted))
}

fn entry(root: &Path, out: &StorePath) -> PathBuf {
    let key: String = trace::sha256(out.base_name().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    root.join(key)
}

/// The entry at `dir`, in a layer `trusted` or not: in one that is not, a
/// `refs` another user owns or can write is no entry.
fn read(dir: &Path, out: &StorePath, touch: bool, trusted: bool) -> Option<Pulled> {
    let (f, _) = cachefs::open_layer_entry(&dir.join(REFS), trusted).file()?;
    let refs = io::read_to_string(f).ok()?;
    let references = (refs.lines())
        .map(|l| StorePath::from_base_name(l).ok())
        .collect::<Option<_>>()?;
    let root = dir.join(out.base_name());
    fs::symlink_metadata(&root).ok()?;
    if touch {
        cachefs::touch(dir);
    }
    Some(Pulled { root, references })
}

// reads the thread's session: never inlined into a function that forces
// (ARCHITECTURE.md, "Changing the evaluator")
#[inline(never)]
pub fn get(out: &StorePath) -> Option<Arc<Pulled>> {
    find(out).map(Arc::new)
}

/// Adds `out` to `--cache-dir`, unless a layer has it. `fetch` restores it
/// into the given directory under its base name. An entry a concurrent writer
/// published first wins. A read-only cache stores nothing, so an output in no
/// layer fails, as an input does.
pub fn put(
    out: &StorePath,
    references: &BTreeSet<StorePath>,
    fetch: impl FnOnce(&Path) -> Result<()>,
) -> Result<Arc<Pulled>> {
    if let Some(p) = find(out) {
        return Ok(Arc::new(p));
    }
    let Some((root, ..)) = layers().find(|(_, writable, _)| *writable) else {
        return Err(Error::Store(
            match cachefs::is_read_only() {
                true => "it is not in the cache, and --cache-read-only keeps iets from storing it",
                false => "no cache directory is known",
            }
            .into(),
        ));
    };
    if !cachefs::prepare(&root, Shape::Dirs, false) {
        return Err(Error::Store(format!(
            "the cache '{}' cannot be used",
            root.display()
        )));
    }
    let dir = entry(&root, out);
    // named like a `cachefs` temporary, so the sweep removes a killed writer's
    let staged = (tempfile::Builder::new().prefix(".").suffix(".tmp"))
        .tempdir_in(&root)
        .map_err(|e| Error::io(format!("writing '{}'", root.display()), e))?;
    let tmp = staged.path().to_path_buf();
    let at = |e| Error::io(format!("writing '{}'", tmp.display()), e);
    let filled = fetch(&tmp).and_then(|()| {
        let refs: String = (references.iter())
            .map(|r| format!("{}\n", r.base_name()))
            .collect();
        cachefs::write_atomic(&tmp, REFS, &[refs.as_bytes()]).map_err(at)
    });
    // a torn entry may be in the way
    let published = filled.and_then(|()| {
        if fs::symlink_metadata(&dir).is_ok() && read(&dir, out, true, true).is_none() {
            let _ = fs::remove_dir_all(&dir);
        }
        match fs::rename(&tmp, &dir) {
            Ok(()) => Ok(()),
            Err(_) if read(&dir, out, true, true).is_some() => Ok(()),
            Err(e) => Err(at(e)),
        }
    });
    drop(staged);
    published?;
    cachefs::maybe_sweep(&root, Shape::Dirs, false);
    read(&dir, out, true, true).map(Arc::new).ok_or_else(|| {
        Error::Store(format!(
            "'{out}' vanished from the cache while it was being written"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    #[cfg(unix)]
    use crate::sys::fs::symlink;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::time::SystemTime;
    use tempfile::tempdir;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("00000000000000000000000000000000-{name}")).unwrap()
    }

    fn in_cache<R>(dir: &Path, f: impl FnOnce() -> R) -> R {
        let s = Session::new();
        s.set_cache_dir(dir.to_str().unwrap());
        let _entered = s.enter();
        f()
    }

    #[test]
    fn an_output_is_kept_with_its_references() {
        let d = tempdir().unwrap();
        in_cache(d.path(), || {
            let out = path("out");
            assert_eq!(get(&out), None);
            let refs = BTreeSet::from([path("dep"), out.clone()]);
            let put_ = |text: &'static str| {
                put(&out, &refs, |dir| {
                    fs::write(dir.join(out.base_name()), text).unwrap();
                    Ok(())
                })
                .unwrap()
            };
            let p = put_("one");
            assert_eq!(fs::read_to_string(&p.root).unwrap(), "one");
            assert_eq!(p.references, refs);
            assert_eq!(get(&out), Some(p.clone()));
            // the first entry stays
            assert_eq!(put_("two"), p);
            assert_eq!(fs::read_to_string(&p.root).unwrap(), "one");
            assert_eq!(get(&path("other")), None);
        });
    }

    #[test]
    fn a_failed_fetch_leaves_no_entry() {
        let d = tempdir().unwrap();
        in_cache(d.path(), || {
            let out = path("out");
            let r = put(&out, &BTreeSet::new(), |dir| {
                fs::write(dir.join(out.base_name()), "half").unwrap();
                Err(Error::Protocol("connection reset".into()))
            });
            assert!(r.is_err());
            assert_eq!(get(&out), None);
            let left: Vec<_> = fs::read_dir(d.path().join("outputs"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(left, ["version"], "{left:?}");
        });
    }

    #[test]
    fn a_read_only_cache_reads_the_base_and_stores_nothing() {
        let (d, base) = (tempdir().unwrap(), tempdir().unwrap());
        let out = path("out");
        let s = Session::new();
        s.set_cache_dir(d.path().to_str().unwrap());
        s.set_cache_base_dir(base.path().to_str().unwrap());
        let _entered = s.enter();
        let dir = entry(&base.path().join("outputs"), &out);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(out.base_name()), "based").unwrap();
        fs::write(dir.join(REFS), "").unwrap();
        let old = fs::metadata(&dir).unwrap().modified().unwrap();
        let p = get(&out).expect("the base's entry");
        assert_eq!(fs::read_to_string(&p.root).unwrap(), "based");
        assert_eq!(fs::metadata(&dir).unwrap().modified().unwrap(), old);
        s.set_cache_read_only();
        let other = path("other");
        let r = put(&other, &BTreeSet::new(), |_| {
            panic!("fetched into a read-only cache")
        });
        assert!(r.unwrap_err().to_string().contains("--cache-read-only"));
        assert!(!d.path().join("outputs").exists());
    }

    /// A primary whose store links to the base's is the base, which a hit
    /// leaves as it is.
    #[cfg(unix)]
    #[test]
    fn a_primary_store_that_links_to_the_base_is_the_base() {
        let (d, base) = (tempdir().unwrap(), tempdir().unwrap());
        let out = path("out");
        let s = Session::new();
        s.set_cache_dir(d.path().to_str().unwrap());
        s.set_cache_base_dir(base.path().to_str().unwrap());
        let _entered = s.enter();
        let dir = entry(&base.path().join("outputs"), &out);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(out.base_name()), "based").unwrap();
        fs::write(dir.join(REFS), "").unwrap();
        let old = SystemTime::UNIX_EPOCH;
        fs::File::open(&dir).unwrap().set_modified(old).unwrap();
        symlink(base.path().join("outputs"), d.path().join("outputs")).unwrap();
        assert!(get(&out).is_some());
        assert_eq!(fs::metadata(&dir).unwrap().modified().unwrap(), old);
    }

    /// A primary read as it stands is not made private, so under
    /// `--cache-read-only` one that others can write is not read, nor an
    /// entry whose `refs` they can write.
    #[cfg(unix)]
    #[test]
    fn a_read_only_primary_others_could_write_is_not_read() {
        let d = tempdir().unwrap();
        let out = path("out");
        let s = Session::new();
        s.set_cache_dir(d.path().to_str().unwrap());
        let _entered = s.enter();
        let stored = put(&out, &BTreeSet::new(), |dir| {
            fs::write(dir.join(out.base_name()), "x").unwrap();
            Ok(())
        })
        .unwrap();
        s.set_cache_read_only();
        assert_eq!(get(&out), Some(stored));
        let mode = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        let root = d.path().join("outputs");
        let refs = entry(&root, &out).join(REFS);
        mode(&root, 0o777);
        assert_eq!(get(&out), None);
        mode(&root, 0o755);
        mode(&refs, 0o666);
        assert_eq!(get(&out), None);
        mode(&refs, 0o644);
        assert!(get(&out).is_some());
    }

    #[test]
    fn an_entry_without_its_references_is_not_one() {
        let d = tempdir().unwrap();
        in_cache(d.path(), || {
            let out = path("out");
            let dir = entry(&d.path().join("outputs"), &out);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(out.base_name()), "torn").unwrap();
            assert_eq!(get(&out), None);
            let p = put(&out, &BTreeSet::new(), |dir| {
                fs::write(dir.join(out.base_name()), "whole").unwrap();
                Ok(())
            })
            .unwrap();
            assert_eq!(fs::read_to_string(&p.root).unwrap(), "whole");
        });
    }
}
