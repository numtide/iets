//! Outputs copied from a builder with a store of its own, for import from
//! derivation without a local store.
//!
//! `<cache root>/outputs` follows `crate::cachefs`'s rules. An entry is a
//! directory named by the sha256 of the output's base name. It holds the
//! output under its base name, and `refs`, one referenced base name per
//! line. `refs` is written last, so an entry that has it is whole.
//!
//! Unlike the input store, entries do not verify themselves: an
//! input-addressed output is named by its derivation, not its bytes. An
//! entry is trusted as far as the builder that made it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

fn store() -> Option<PathBuf> {
    Some(cachefs::root(None)?.join("outputs"))
}

fn entry(root: &Path, out: &StorePath) -> PathBuf {
    let key: String = trace::sha256(out.base_name().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    root.join(key)
}

fn read(dir: &Path, out: &StorePath) -> Option<Pulled> {
    let refs = fs::read_to_string(dir.join(REFS)).ok()?;
    let references = (refs.lines())
        .map(|l| StorePath::from_base_name(l).ok())
        .collect::<Option<_>>()?;
    let root = dir.join(out.base_name());
    fs::symlink_metadata(&root).ok()?;
    cachefs::touch(dir);
    Some(Pulled { root, references })
}

// reads the thread's session: never inlined into a function that forces
// (ARCHITECTURE.md, "Changing the evaluator")
#[inline(never)]
pub fn get(out: &StorePath) -> Option<Arc<Pulled>> {
    let root = store()?;
    read(&entry(&root, out), out).map(Arc::new)
}

/// Adds `out`. `fetch` restores it into the given directory under its base
/// name. An entry a concurrent writer published first wins.
pub fn put(
    out: &StorePath,
    references: &BTreeSet<StorePath>,
    fetch: impl FnOnce(&Path) -> Result<()>,
) -> Result<Arc<Pulled>> {
    let root = store().ok_or_else(|| Error::Store("no cache directory is known".into()))?;
    if !cachefs::prepare(&root, Shape::Dirs, false) {
        return Err(Error::Store(format!(
            "the cache '{}' cannot be used",
            root.display()
        )));
    }
    let dir = entry(&root, out);
    if let Some(p) = read(&dir, out) {
        return Ok(Arc::new(p));
    }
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
        if fs::symlink_metadata(&dir).is_ok() && read(&dir, out).is_none() {
            let _ = fs::remove_dir_all(&dir);
        }
        match fs::rename(&tmp, &dir) {
            Ok(()) => Ok(()),
            Err(_) if read(&dir, out).is_some() => Ok(()),
            Err(e) => Err(at(e)),
        }
    });
    drop(staged);
    published?;
    cachefs::maybe_sweep(&root, Shape::Dirs, false);
    read(&dir, out)
        .map(Arc::new)
        .ok_or_else(|| Error::Store(format!("the cache lost '{out}' as it was written")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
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
