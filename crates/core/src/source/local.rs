//! A local tree. The working tree of an SCM is copied the way
//! git.cc:getAccessorFromWorkdir does it: the files the SCM tracks
//! (`scm`), with the working tree contents and modes; nothing untracked.
//! A plain directory is copied whole (path.cc). The copy is virtual: the
//! store path is computed from the NAR hash and registered as a
//! `SourceOrigin`, so reads under it go to the working tree
//! (`store_hooks::locate`); nothing is fetched and the store is never
//! consulted. The SCM records its own observations and the copied file set
//! is a `Tree` observation, so the tracing cache follows the tree.

use crate::sys::fs::mtime_secs;
use crate::sys::{self, OsStrExt};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::{fs, io, mem, thread};

use super::scm::{self, Commit, CommitOpen, Entry, Scm, Snapshot, WorkdirMeta, git};
use super::{AttrVal, Attrs, Tree, store_commit};
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos};
use crate::store::hash::{Hash, HashAlgo, Hasher, compress_hash};
use crate::store::nar;
use crate::store::path::{StorePath, StorePathError, split_store_path};
use crate::store::source::{SourceOrigin, Src, SrcPath};
use crate::syntax::symbol::FxHashSet;
use crate::trace::{self, Kind, Trace, TreeFp};
use crate::treestore;
use crate::{fetch, session};

/// The real content-addressed store path produced when a [`LazyRoot`] is hashed.
#[derive(Clone, Debug)]
pub struct HashedRoot {
    pub path: StorePath,
    pub hash: Hash,
    pub nar_size: u64,
    /// Newest `lstat` mtime in seconds, populated for `path:` roots.
    pub mtime: Option<i64>,
}

/// How a [`LazyRoot`] resolves its full NAR hash and metadata.
pub enum LazyKind {
    Path,
    Tracked {
        scm: &'static dyn Scm,
        submodules: bool,
        gitlinks: Vec<PathBuf>,
        missing_skipped: bool,
    },
    /// An immutable pinned SCM revision (for example `Src::GitTree`).
    Commit,
}

/// An unhashed virtual flake root mounted at a deterministic store path.
pub struct LazyRoot {
    pub at: SrcPath,
    pub kind: LazyKind,
    hashed: Mutex<Option<HashedRoot>>,
    meta: Mutex<Option<WorkdirMeta>>,
}

impl LazyRoot {
    fn new(at: SrcPath, kind: LazyKind, meta: Option<WorkdirMeta>) -> Arc<LazyRoot> {
        Arc::new(LazyRoot {
            at,
            kind,
            hashed: Mutex::new(None),
            meta: Mutex::new(meta),
        })
    }

    /// The real store path if this root has already been hashed.
    pub fn hashed_path(&self) -> Option<StorePath> {
        self.hashed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|h| h.path.clone())
    }
}

/// Whether `tree` is a lazy tracked root without its `HEAD` and dirtiness,
/// which [`lazy_tree_with_meta`] adds.
pub(crate) fn lacks_meta(ev: &Evaluator, tree: &Tree) -> bool {
    !tree.attrs.contains_key("lastModified")
        && (ev.known.lazy(&tree.path)).is_some_and(|l| matches!(l.kind, LazyKind::Tracked { .. }))
}

/// A deterministic, domain-separated virtual store path for a lazy root so
/// `toString ./.` is stable across runs without hashing the tree.
pub(crate) fn virtual_root_path(
    tag: &[u8],
    key: &[u8],
    name: &str,
) -> Result<StorePath, StorePathError> {
    let mut h = Hasher::new(HashAlgo::Sha256);
    h.update(b"iets-lazy-root\0");
    h.update(tag);
    h.update(b"\0");
    h.update(key);
    let compressed = compress_hash(&h.finish(), 20);
    StorePath::new(&compressed, name)
}

/// Mounts a `path:` directory lazily without walking or hashing it.
pub fn lazy_path_source(ev: &mut Evaluator, dir: &Path, pos: Pos) -> EvalResult<Tree> {
    let key = sys::path_to_internal(dir);
    let path = virtual_root_path(b"path", &key, "source")
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    if ev.known.lazy(&path).is_none() {
        ev.known.add_lazy(
            path.clone(),
            LazyRoot::new(SrcPath::fs(dir, None), LazyKind::Path, None),
        );
    }
    let attrs = Attrs::from([
        ("type".into(), AttrVal::Str("path".into())),
        (
            "path".into(),
            AttrVal::Str(dir.to_string_lossy().into_owned()),
        ),
    ]);
    Ok(Tree {
        path,
        attrs,
        subdir: String::new(),
        counter: None,
    })
}

/// Mounts an SCM working tree lazily: reads the tracked file list, leaving
/// `HEAD`, dirtiness (unless `submodules` is set), and the full NAR hash for
/// when they are forced.
pub fn lazy_tracked_source(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    subdir: &str,
    submodules: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let tag = if submodules {
        b"tracked-submodules".as_slice()
    } else {
        b"tracked".as_slice()
    };
    let key = sys::path_to_internal(root);
    let path = virtual_root_path(tag, &key, "source")
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    let lazy = match ev.known.lazy(&path) {
        Some(lazy) => lazy,
        None => {
            let lazy = tracked_root(ev, scm, root, submodules, pos)?;
            ev.known.add_lazy(path.clone(), lazy)
        }
    };
    let mut attrs = workdir_base_attrs(scm, root);
    let meta = lazy.meta.lock().unwrap_or_else(PoisonError::into_inner);
    let counter = meta
        .as_ref()
        .and_then(|m| apply_workdir_meta(&mut attrs, scm, root, m));
    drop(meta);
    if submodules {
        attrs.insert("submodules".into(), AttrVal::Bool(true));
    }
    Ok(Tree {
        path,
        attrs,
        subdir: subdir.to_string(),
        counter,
    })
}

/// The lazy root of an SCM working tree, with the list of its tracked files.
fn tracked_root(
    ev: &Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    submodules: bool,
    pos: Pos,
) -> EvalResult<Arc<LazyRoot>> {
    let io = |e: String| Error::boxed(ErrorKind::Io, e, pos);
    let (files, gitlinks, missing_skipped, meta) = if submodules {
        let mut at = scm.snapshot(ev.trace(), root).map_err(io)?;
        let within = ev.confined().then_some(root);
        add_submodules(ev.trace(), scm, root, &mut at, within).map_err(io)?;
        let meta = WorkdirMeta {
            dirty: at.dirty,
            rev: at.rev,
            last_modified: at.last_modified,
            countable: at.countable,
            deleted: Vec::new(),
        };
        (at.files, Vec::new(), false, Some(meta))
    } else {
        let tracked = scm.tracked_files(ev.trace(), root).map_err(io)?;
        (
            tracked.files,
            tracked.gitlinks,
            tracked.missing_skipped,
            tracked.meta,
        )
    };
    let accepted = Arc::new(accepted_set(root, files));
    Ok(LazyRoot::new(
        SrcPath::fs(root, Some(accepted)),
        LazyKind::Tracked {
            scm,
            submodules,
            gitlinks,
            missing_skipped,
        },
        meta,
    ))
}

/// Mounts a pinned revision lazily under store name `name` when the SCM
/// supports on-demand reads. Returns `Ok(None)` when `rev` is missing.
pub(crate) fn lazy_commit_tree(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    rev: &str,
    name: &str,
    shallow: bool,
    pos: Pos,
) -> EvalResult<Option<Tree>> {
    let opened = scm
        .open_commit(root, rev)
        .map_err(|e| Error::boxed(ErrorKind::Io, e, pos))?;
    let (at, last_modified) = match opened {
        CommitOpen::Unsupported => {
            let mut tree = commit_tree(ev, scm, root, rev, name, false, None, false, false, pos)?;
            if shallow && let Some(t) = &mut tree {
                t.counter = None;
            }
            return Ok(tree);
        }
        CommitOpen::Missing => return Ok(None),
        CommitOpen::Ready { at, last_modified } => (at, last_modified),
    };
    let mut key = sys::path_to_internal(root);
    key.push(0);
    key.extend_from_slice(rev.as_bytes());
    let path = virtual_root_path(b"commit", &key, name)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    if ev.known.lazy(&path).is_none() {
        ev.known
            .add_lazy(path.clone(), LazyRoot::new(at, LazyKind::Commit, None));
    }
    let mut attrs = workdir_base_attrs(scm, root);
    attrs.insert("rev".into(), AttrVal::Str(rev.to_string()));
    attrs.insert("lastModified".into(), AttrVal::Int(last_modified));
    attrs.insert("submodules".into(), AttrVal::Bool(false));
    Ok(Some(Tree {
        path,
        attrs,
        subdir: String::new(),
        counter: (!shallow).then(|| (scm, root.to_path_buf())),
    }))
}

/// Mounts a pinned revision lazily when the SCM supports on-demand reads.
pub fn lazy_commit_source(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    rev: &str,
    subdir: &str,
    shallow: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let Some(mut tree) = lazy_commit_tree(ev, scm, root, rev, "source", shallow, pos)? else {
        return Err(Error::boxed(
            ErrorKind::Io,
            format!(
                "iets: the {} repository at '{}' has no revision {rev}; \
                 check it out and name the directory instead",
                scm.title(),
                root.display()
            ),
            pos,
        ));
    };
    tree.subdir = subdir.to_string();
    Ok(tree)
}

/// Resolves and caches the SCM metadata of a lazy tracked root.
pub(crate) fn force_lazy_meta(
    ev: &Evaluator,
    mount: &StorePath,
    pos: Pos,
) -> EvalResult<WorkdirMeta> {
    let Some(lazy) = ev.known.lazy(mount) else {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!("iets: '{mount}' is not a lazy root"),
            pos,
        ));
    };
    let LazyKind::Tracked {
        scm,
        gitlinks,
        missing_skipped,
        ..
    } = &lazy.kind
    else {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!("iets: '{mount}' is not a tracked lazy root"),
            pos,
        ));
    };
    let mut slot = lazy.meta.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(meta) = slot.as_ref() {
        return Ok(meta.clone());
    }
    let root = lazy.at.local().expect("tracked lazy root is on disk");
    let meta = scm
        .workdir_meta(ev.trace(), &root, gitlinks, *missing_skipped)
        .map_err(|e| Error::boxed(ErrorKind::Io, e, pos))?;
    *slot = Some(meta.clone());
    Ok(meta)
}

/// Builds a [`Tree`] carrying the resolved SCM metadata for a lazy tracked
/// root while keeping `outPath` and `narHash` lazy.
pub(crate) fn lazy_tree_with_meta(ev: &Evaluator, mount: &StorePath, pos: Pos) -> EvalResult<Tree> {
    let Some(lazy) = ev.known.lazy(mount) else {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!("iets: '{mount}' is not a lazy root"),
            pos,
        ));
    };
    let LazyKind::Tracked {
        scm, submodules, ..
    } = lazy.kind
    else {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!("iets: '{mount}' is not a tracked lazy root"),
            pos,
        ));
    };
    let root = lazy.at.local().expect("tracked lazy root is on disk");
    let meta = force_lazy_meta(ev, mount, pos)?;
    let mut attrs = workdir_base_attrs(scm, &root);
    let counter = apply_workdir_meta(&mut attrs, scm, &root, &meta);
    if submodules {
        attrs.insert("submodules".into(), AttrVal::Bool(true));
    }
    Ok(Tree {
        path: mount.clone(),
        attrs,
        subdir: String::new(),
        counter,
    })
}

/// Drops `deleted` files and any ancestor directories below `root` that have
/// no remaining tracked descendants, matching `accepted_set` after removal.
fn prune_deleted(
    root: &Path,
    accepted: &HashSet<PathBuf>,
    deleted: &[PathBuf],
) -> HashSet<PathBuf> {
    let mut acc = accepted.clone();
    let mut candidates = HashSet::new();
    for d in deleted {
        if acc.remove(d) {
            let mut p = d.parent();
            while let Some(dir) = p.filter(|dir| *dir != root) {
                if !candidates.insert(dir.to_path_buf()) {
                    break;
                }
                p = dir.parent();
            }
        }
    }
    if candidates.is_empty() {
        return acc;
    }
    let mut children: HashMap<PathBuf, usize> = candidates.iter().map(|c| (c.clone(), 0)).collect();
    for p in &acc {
        if let Some(parent) = p.parent()
            && let Some(n) = children.get_mut(parent)
        {
            *n += 1;
        }
    }
    let mut ordered: Vec<PathBuf> = candidates.into_iter().collect();
    ordered.sort_by_key(|p| usize::MAX - p.as_os_str().len());
    for dir in ordered {
        if children.get(&dir).copied().unwrap_or(0) == 0
            && acc.remove(&dir)
            && let Some(parent) = dir.parent()
            && let Some(n) = children.get_mut(parent)
        {
            *n = n.saturating_sub(1);
        }
    }
    acc
}

/// Hashes a lazy root once, registers its real content-addressed store path in
/// `ev.known`, and records the matching whole-tree observation.
pub(crate) fn force_lazy_root(
    ev: &mut Evaluator,
    mount: &StorePath,
    pos: Pos,
) -> EvalResult<HashedRoot> {
    let Some(lazy) = ev.known.lazy(mount) else {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!("iets: '{mount}' is not a lazy root"),
            pos,
        ));
    };
    let mut slot = lazy.hashed.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(done) = slot.as_ref() {
        return Ok(done.clone());
    }
    let flake_name = ev.known.get(mount).and_then(|k| k.flake);
    let done = match &lazy.kind {
        LazyKind::Path => {
            let dir = lazy.at.local().expect("path lazy root is on disk");
            let mut fp = ev.trace().fp(&dir);
            let (hash, nar_size, mtime) = dump_and_max_mtime(&dir, &mut fp).map_err(|e| {
                Error::boxed(
                    ErrorKind::Io,
                    format!("copying '{}' to the store: {e}", dir.display()),
                    pos,
                )
            })?;
            record_path_tree(ev.trace(), &dir, &hash, mtime, fp);
            let path = treestore::store_path(mount.name(), &hash)
                .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
            ev.known.add(
                path.clone(),
                SourceOrigin::tree(SrcPath::fs(&dir, None), hash, nar_size),
            );
            HashedRoot {
                path,
                hash,
                nar_size,
                mtime: Some(mtime),
            }
        }
        LazyKind::Tracked { .. } => {
            let meta = force_lazy_meta(ev, mount, pos)?;
            let Src::Fs { root, accepted } = &lazy.at.src else {
                unreachable!("tracked lazy root is on disk");
            };
            let base = accepted.as_ref().expect("tracked lazy root is filtered");
            let accepted = if !meta.deleted.iter().any(|d| base.contains(d)) {
                Arc::clone(base)
            } else {
                Arc::new(prune_deleted(root, base, &meta.deleted))
            };
            let (path, hash, nar_size) = hash_tracked_tree(ev, root, mount.name(), accepted, pos)?;
            HashedRoot {
                path,
                hash,
                nar_size,
                mtime: None,
            }
        }
        LazyKind::Commit => {
            let mut h = Hasher::new(HashAlgo::Sha256);
            lazy.at.nar(&mut h).map_err(|e| {
                Error::boxed(
                    ErrorKind::Io,
                    format!("copying '{mount}' to the store: {e}"),
                    pos,
                )
            })?;
            let nar_size = h.bytes_written();
            let hash = h.finish();
            let path = treestore::store_path(mount.name(), &hash)
                .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
            ev.known.add(
                path.clone(),
                SourceOrigin::tree(lazy.at.clone(), hash, nar_size),
            );
            HashedRoot {
                path,
                hash,
                nar_size,
                mtime: None,
            }
        }
    };
    if let Some(name) = flake_name {
        ev.known.name_flake(&done.path, name);
    }
    ev.note_root_hash();
    *slot = Some(done.clone());
    Ok(done)
}

/// If `path` is under a lazy virtual root, hashes that root and returns the
/// real store path and `path` rewritten under it.
pub(crate) fn materialize_lazy_path(
    ev: &mut Evaluator,
    path: &[u8],
    pos: Pos,
) -> EvalResult<Option<(StorePath, Vec<u8>)>> {
    let Some((base, rest)) = split_store_path(path) else {
        return Ok(None);
    };
    let Ok(base) = str::from_utf8(base) else {
        return Ok(None);
    };
    let Ok(sp) = StorePath::from_base_name(base) else {
        return Ok(None);
    };
    if ev.known.lazy(&sp).is_none() {
        return Ok(None);
    }
    let hashed = force_lazy_root(ev, &sp, pos)?;
    let mut out = hashed.path.to_full_string().into_bytes();
    out.extend_from_slice(rest);
    Ok(Some((hashed.path, out)))
}

fn workdir_base_attrs(scm: &dyn Scm, root: &Path) -> Attrs {
    Attrs::from([
        ("type".into(), AttrVal::Str(scm.name().into())),
        (
            "url".into(),
            AttrVal::Str(format!(
                "file://{}",
                String::from_utf8_lossy(&sys::path_to_internal(root))
            )),
        ),
    ])
}

fn apply_workdir_meta(
    attrs: &mut Attrs,
    scm: &'static dyn Scm,
    root: &Path,
    meta: &WorkdirMeta,
) -> Option<(&'static dyn Scm, PathBuf)> {
    attrs.insert("lastModified".into(), AttrVal::Int(meta.last_modified));
    // fetchTree.cc:emitTreeAttrs: a dirty tree shows no count
    let counts = meta.countable && !meta.dirty && meta.rev.is_some();
    match &meta.rev {
        Some(h) if meta.dirty => {
            attrs.insert(
                "dirtyShortRev".into(),
                AttrVal::Str(format!("{}-dirty", &h[..h.len().min(7)])),
            );
            attrs.insert("dirtyRev".into(), AttrVal::Str(format!("{h}-dirty")));
        }
        Some(h) => {
            attrs.insert("rev".into(), AttrVal::Str(h.clone()));
        }
        None => {}
    }
    counts.then(|| (scm, root.to_path_buf()))
}

fn hash_tracked_tree(
    ev: &mut Evaluator,
    root: &Path,
    name: &str,
    accepted: Arc<HashSet<PathBuf>>,
    pos: Pos,
) -> EvalResult<(StorePath, Hash, u64)> {
    let mut fp = ev.trace().fp(root);
    let mut filter = |p: &Path, t: nar::FileType| {
        let keep = accepted.contains(p);
        if let Some(fp) = &mut fp {
            fp.entry(p, t, keep);
        }
        keep
    };
    let (hash, nar_size) =
        nar::nar_hash_filtered(root, HashAlgo::Sha256, &mut filter).map_err(|e| {
            Error::boxed(
                ErrorKind::Io,
                format!("copying '{}' to the store: {e}", root.display()),
                pos,
            )
        })?;
    ev.trace()
        .tree_external(root, trace::hash_to_digest(&hash), &accepted, fp);
    let path = treestore::store_path(name, &hash)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    ev.known.add(
        path.clone(),
        SourceOrigin::tree(SrcPath::fs(root, Some(accepted)), hash, nar_size),
    );
    Ok((path, hash, nar_size))
}

/// A directory copied whole, as a `path:` input.
pub fn path_source(ev: &mut Evaluator, dir: &Path, pos: Pos) -> EvalResult<Tree> {
    let (hash, mtime) = path_tree(ev, dir, None, pos)?.expect("no hash to match");
    let mut attrs = Attrs::new();
    attrs.insert("type".into(), AttrVal::Str("path".into()));
    attrs.insert(
        "path".into(),
        AttrVal::Str(dir.to_string_lossy().into_owned()),
    );
    attrs.insert("narHash".into(), AttrVal::Str(hash.to_sri()));
    attrs.insert("lastModified".into(), AttrVal::Int(mtime.max(0) as u64));
    let path = treestore::store_path("source", &hash)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    Ok(Tree {
        path,
        attrs,
        subdir: String::new(),
        counter: None,
    })
}

/// NAR hash of a whole directory and the newest `lstat` mtime in it. A tree
/// that is not `expect` is not made readable, and `Err` has its hash.
pub fn path_tree(
    ev: &mut Evaluator,
    dir: &Path,
    expect: Option<&Hash>,
    pos: Pos,
) -> EvalResult<Result<(Hash, i64), Hash>> {
    let io = |e: io::Error| {
        Error::boxed(
            ErrorKind::Io,
            format!("copying '{}' to the store: {e}", dir.display()),
            pos,
        )
    };
    let mut fp = ev.trace().fp(dir);
    let (hash, nar_size, mtime) = dump_and_max_mtime(dir, &mut fp).map_err(io)?;
    if expect.is_some_and(|e| *e != hash) {
        return Ok(Err(hash));
    }
    record_path_tree(ev.trace(), dir, &hash, mtime, fp);
    let sp = treestore::store_path("source", &hash)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    ev.known.add(
        sp,
        SourceOrigin::tree(SrcPath::fs(dir, None), hash, nar_size),
    );
    Ok(Ok((hash, mtime)))
}

fn record_path_tree(trace: &Trace, dir: &Path, hash: &Hash, mtime: i64, fp: Option<TreeFp>) {
    if fp.as_ref().is_none_or(|fp| !fp.is_complete()) {
        // A later stat walk cannot validate the mtime this walk returned.
        trace.mark_uncacheable();
    } else if is_store_path_of(dir, hash) {
        trace.stat(dir.as_os_str().as_bytes(), false, trace::Kind::Directory);
    } else {
        trace.tree_dated(dir, trace::hash_to_digest(hash), mtime, fp);
    }
}

/// Whether `dir` is the store path that `hash` and the path's own name
/// compute: a locked input that is already in `/nix/store`. The tracing cache
/// then checks that it is still there and walks none of it, as it does for an
/// input store entry (docs/explanation/caching.md).
fn is_store_path_of(dir: &Path, hash: &Hash) -> bool {
    let Some(p) = dir.to_str().and_then(|s| StorePath::parse(s).ok()) else {
        return false;
    };
    treestore::store_path(p.name(), hash).is_ok_and(|q| q == p)
}

/// One walk for both answers, like `dumpPathAndGetMtime`: the dump already reaches every
/// entry in the tree, so the newest `lstat` mtime comes from its filter callback instead of a
/// second recursive `read_dir`.
fn dump_and_max_mtime(dir: &Path, fp: &mut Option<TreeFp>) -> io::Result<(Hash, u64, i64)> {
    if let Some(fp) = fp {
        let mut filter = |p: &Path, t| {
            fp.entry(p, t, true);
            true
        };
        let (hash, nar_size) = nar::nar_hash_filtered(dir, HashAlgo::Sha256, &mut filter)?;
        return Ok((hash, nar_size, fp.newest()));
    }

    let mut mtime = mtime_secs(&fs::symlink_metadata(dir)?);
    let mut filter = |p: &Path, _| {
        if let Ok(st) = fs::symlink_metadata(p) {
            mtime = mtime.max(mtime_secs(&st));
        }
        true
    };
    let (hash, nar_size) = nar::nar_hash_filtered(dir, HashAlgo::Sha256, &mut filter)?;
    Ok((hash, nar_size, mtime))
}

/// The filter set for the NAR dump: every tracked file and the directories
/// above it (CanonPath::isAllowed on the allow-list accessor).
pub fn accepted_set(root: &Path, mut files: HashSet<PathBuf>) -> HashSet<PathBuf> {
    files.remove(root);
    let mut seen: FxHashSet<&Path> = FxHashSet::default();
    seen.reserve(files.len() / 8);
    for f in &files {
        let mut p = f.parent();
        while let Some(dir) = p.filter(|d| *d != root) {
            if !seen.insert(dir) {
                break;
            }
            p = dir.parent();
        }
    }
    let dirs: Vec<PathBuf> = seen.into_iter().map(Path::to_path_buf).collect();
    files.extend(dirs);
    files
}

/// The working tree of an SCM, with the flake's `subdir` carried through.
pub fn tracked_source(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    subdir: &str,
    submodules: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let (mut tree, _) = workdir(ev, scm, root, "source", false, submodules, pos)?;
    if submodules {
        tree.attrs.insert("submodules".into(), AttrVal::Bool(true));
    }
    tree.subdir = subdir.to_string();
    Ok(tree)
}

/// The tree of `rev` in the repository at `root`
/// (git.cc:getAccessorFromCommit), under the store `name`, without what
/// `Scm::export_ignored` drops when `export` is set. When `submodules` is
/// set, it holds the ref the commit was asked by, and each submodule is
/// fetched and mounted. A submodule may be on this machine only when
/// `local_ok`. With `lfs`, LFS files hold their objects. `None` when the
/// repository has not got the revision.
#[allow(clippy::too_many_arguments)]
pub fn commit_tree(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    rev: &str,
    name: &str,
    export: bool,
    submodules: Option<&str>,
    local_ok: bool,
    lfs: bool,
    pos: Pos,
) -> EvalResult<Option<Tree>> {
    let commit = scm
        .tree_at(ev.trace(), root, rev, export)
        .and_then(|c| match c {
            Some(mut c) if lfs => {
                fetch::lfs::smudge(ev.trace(), root, rev, &mut c.entries).map(|_| Some(c))
            }
            c => Ok(c),
        })
        .and_then(|c| match (c, submodules) {
            (Some(c), Some(r#ref)) => {
                mount_submodules(ev.trace(), root, c, r#ref, local_ok, lfs).map(Some)
            }
            (c, _) => Ok(c),
        })
        .map_err(|e| Error::boxed(ErrorKind::Io, e, pos))?;
    let Some(commit) = commit else {
        return Ok(None);
    };
    let last_modified = commit.last_modified;
    let (path, hash) = store_commit(ev, name, commit, pos)?;
    Ok(Some(Tree {
        path,
        attrs: Attrs::from([
            ("type".into(), AttrVal::Str(scm.name().into())),
            (
                "url".into(),
                AttrVal::Str(format!(
                    "file://{}",
                    String::from_utf8_lossy(&sys::path_to_internal(root))
                )),
            ),
            ("narHash".into(), AttrVal::Str(hash.to_sri())),
            ("rev".into(), AttrVal::Str(rev.to_string())),
            ("lastModified".into(), AttrVal::Int(last_modified)),
            ("submodules".into(), AttrVal::Bool(submodules.is_some())),
        ]),
        subdir: String::new(),
        counter: Some((scm, root.to_path_buf())),
    }))
}

/// Puts the tree of each submodule of `commit` at its path, fetched in
/// parallel and with its own submodules. `branch = .` in `.gitmodules`
/// stands for `r#ref`.
fn mount_submodules(
    trace: &Trace,
    root: &Path,
    mut commit: Commit,
    r#ref: &str,
    local_ok: bool,
    lfs: bool,
) -> Result<Commit, String> {
    let subs = git::submodules_at(root, &commit.rev)?;
    if subs.is_empty() {
        return Ok(commit);
    }
    let origin = fetch::git::origin_url(root);
    let fetched: Vec<Result<Commit, String>> = thread::scope(|s| {
        let jobs: Vec<_> = subs
            .iter()
            .map(|sub| {
                let origin = &origin;
                s.spawn(session::bind(move || {
                    let url = git::resolve_submodule_url(origin, &sub.url);
                    let branch = match sub.branch.as_str() {
                        "" => None,
                        "." => Some(r#ref),
                        b => Some(b),
                    };
                    let want = fetch::git::Want {
                        url: &url,
                        rev: Some(&sub.rev),
                        r#ref: branch,
                        all_refs: true,
                        local_ok,
                    };
                    let got = fetch::git::open(&want)?;
                    let scm = scm::named("git").expect("iets knows git");
                    let commit = scm.tree_at(&Trace::default(), &got.repo, &got.rev, false)?;
                    let mut commit = commit.ok_or_else(|| {
                        format!("iets: cannot read revision {} of '{url}'", got.rev)
                    })?;
                    if lfs {
                        fetch::lfs::smudge(trace, &got.repo, &got.rev, &mut commit.entries)?;
                    }
                    let local_ok = local_ok && fetch::git::is_local(&url);
                    mount_submodules(trace, &got.repo, commit, &got.r#ref, local_ok, lfs)
                }))
            })
            .collect();
        jobs.into_iter()
            .map(|j| j.join().expect("submodule fetch"))
            .collect()
    });
    for (sub, got) in subs.iter().zip(fetched) {
        let got = got?;
        commit.entries.retain(|(p, _)| p != &sub.path);
        if got.entries.is_empty() {
            commit.entries.push((sub.path.clone(), Entry::Empty));
        }
        for (p, e) in got.entries {
            commit.entries.push(([&sub.path[..], b"/", &p].concat(), e));
        }
    }
    Ok(commit)
}

/// [`commit_tree`] for a flake root, with its `subdir`. The revision has to
/// be there: a root flake is never fetched.
pub fn commit_source(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    rev: &str,
    subdir: &str,
    shallow: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let Some(mut tree) = commit_tree(ev, scm, root, rev, "source", false, None, true, false, pos)?
    else {
        return Err(Error::boxed(
            ErrorKind::Io,
            format!(
                "iets: the {} repository at '{}' has no revision {rev}; \
                 check it out and name the directory instead",
                scm.title(),
                root.display()
            ),
            pos,
        ));
    };
    tree.subdir = subdir.to_string();
    // git.cc:getAccessorFromCommit counts the revisions only without `shallow`
    if shallow {
        tree.counter = None;
    }
    Ok(tree)
}

/// Adds each submodule listed in `.gitmodules` as its own working tree, like
/// git.cc:getAccessorFromWorkdir. A dirty submodule makes the whole tree
/// dirty. A gitlink missing from `.gitmodules` becomes an empty directory.
///
/// The tree can hold a `.git` or a `.gitmodules` that leads anywhere. With
/// `within`, the root of a confined evaluation, neither may leave it.
fn add_submodules(
    trace: &Trace,
    scm: &dyn Scm,
    root: &Path,
    at: &mut Snapshot,
    within: Option<&Path>,
) -> Result<(), String> {
    let modules = root.join(".gitmodules");
    if within.is_some() && fs::symlink_metadata(&modules).is_ok_and(|m| m.is_symlink()) {
        return Err(format!(
            "iets: '{}' is a symlink, which only an impure evaluation follows",
            modules.display()
        ));
    }
    let configured = scm.submodules(trace, root)?;
    let links = mem::take(&mut at.gitlinks);
    at.files.extend(links.iter().cloned());
    let subs = thread::scope(|s| {
        let running: Vec<_> = links
            .iter()
            .filter(|l| configured.contains(*l))
            .map(|l| s.spawn(move || submodule(trace, scm, l, within)))
            .collect();
        running
            .into_iter()
            .map(|h| h.join().expect("submodule snapshot"))
            .collect::<Result<Vec<_>, _>>()
    })?;
    for sub in subs {
        at.dirty |= sub.dirty;
        at.files.extend(sub.files);
    }
    Ok(())
}

fn submodule(
    trace: &Trace,
    scm: &dyn Scm,
    root: &Path,
    within: Option<&Path>,
) -> Result<Snapshot, String> {
    let marker = scm.root_marker(root);
    if trace.stat_now(marker.as_os_str().as_bytes(), true) == Kind::Missing {
        return Err(format!(
            "iets: the submodule '{}' is not checked out; run `git submodule update --init`",
            root.display()
        ));
    }
    if let Some(top) = within
        && !git::is_absorbed(trace, top, root)
    {
        // git moves a directory, but not the target of a `.git` file
        let remedy = match fs::symlink_metadata(root.join(".git")) {
            Ok(m) if m.is_dir() => "; `git submodule absorbgitdirs` moves it there",
            _ => "",
        };
        return Err(format!(
            "iets: the Git directory of the submodule '{}' is not in the one of '{}', so only an \
             impure evaluation reads it{remedy}",
            root.display(),
            top.display()
        ));
    }
    let mut at = scm.snapshot(trace, root)?;
    add_submodules(trace, scm, root, &mut at, within)?;
    Ok(at)
}

fn prepare_workdir(
    ev: &Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    export: bool,
    submodules: bool,
    pos: Pos,
) -> EvalResult<(Arc<HashSet<PathBuf>>, WorkdirMeta)> {
    let io = |e: String| Error::boxed(ErrorKind::Io, e, pos);
    let mut at = scm.snapshot(ev.trace(), root).map_err(io)?;
    if submodules {
        let within = ev.confined().then_some(root);
        add_submodules(ev.trace(), scm, root, &mut at, within).map_err(io)?;
    }
    let mut accepted = accepted_set(root, at.files);
    if export {
        let dropped = scm
            .export_ignored(ev.trace(), root, &accepted)
            .map_err(|e| Error::boxed(ErrorKind::Io, e, pos))?;
        accepted.retain(|p| {
            !p.ancestors()
                .take_while(|a| *a != root)
                .any(|a| dropped.contains(a))
        });
    }
    let meta = WorkdirMeta {
        dirty: at.dirty,
        rev: at.rev,
        last_modified: at.last_modified,
        countable: at.countable,
        deleted: Vec::new(),
    };
    Ok((Arc::new(accepted), meta))
}

/// Like [`workdir`], resolving SCM metadata and `export-ignore` immediately
/// (for commit verification and dirty warnings) while deferring the NAR hash
/// until `outPath` or `narHash` is forced.
pub(crate) fn lazy_workdir(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    name: &str,
    export: bool,
    submodules: bool,
    pos: Pos,
) -> EvalResult<(Tree, bool)> {
    let (accepted, meta) = prepare_workdir(ev, scm, root, export, submodules, pos)?;
    let tag: &[u8] = match (submodules, export) {
        (false, false) => b"tracked",
        (true, false) => b"tracked-submodules",
        (false, true) => b"tracked-export",
        (true, true) => b"tracked-submodules-export",
    };
    let key = sys::path_to_internal(root);
    let path = virtual_root_path(tag, &key, name)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    let mut attrs = workdir_base_attrs(scm, root);
    let counter = apply_workdir_meta(&mut attrs, scm, root, &meta);
    let dirty = meta.dirty;
    if ev.known.lazy(&path).is_none() {
        let lazy = LazyRoot::new(
            SrcPath::fs(root, Some(accepted)),
            LazyKind::Tracked {
                scm,
                submodules,
                gitlinks: Vec::new(),
                missing_skipped: false,
            },
            Some(meta),
        );
        ev.known.add_lazy(path.clone(), lazy);
    }
    let tree = Tree {
        path,
        attrs,
        subdir: String::new(),
        counter,
    };
    Ok((tree, dirty))
}

/// The working tree of an SCM under the store name `name`, without what
/// `Scm::export_ignored` drops when `export` is set, and whether it is dirty.
pub fn workdir(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    name: &str,
    export: bool,
    submodules: bool,
    pos: Pos,
) -> EvalResult<(Tree, bool)> {
    let (accepted, meta) = prepare_workdir(ev, scm, root, export, submodules, pos)?;
    let (path, hash, _) = hash_tracked_tree(ev, root, name, accepted, pos)?;
    let mut attrs = workdir_base_attrs(scm, root);
    attrs.insert("narHash".into(), AttrVal::Str(hash.to_sri()));
    let counter = apply_workdir_meta(&mut attrs, scm, root, &meta);
    let tree = Tree {
        path,
        attrs,
        subdir: String::new(),
        counter,
    };
    Ok((tree, meta.dirty))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, SystemTime};

    use crate::store::hash;
    use crate::store::nar::tests::{Tree, tree};
    use rstest::rstest;

    /// Only the fixed-output path of the hash itself skips the walk: another
    /// hash under the same name, another name, a path below it and a
    /// directory outside the store all keep their `Tree` observation.
    #[test]
    fn is_store_path_of_takes_only_the_path_its_hash_computes() {
        let hash = hash::hash_bytes(HashAlgo::Sha256, b"a tree");
        let other = hash::hash_bytes(HashAlgo::Sha256, b"another tree");
        let p = treestore::store_path("source", &hash).unwrap().to_string();
        assert!(is_store_path_of(Path::new(&p), &hash));
        assert!(!is_store_path_of(Path::new(&p), &other));
        assert!(!is_store_path_of(Path::new(&format!("{p}x")), &hash));
        assert!(!is_store_path_of(Path::new(&format!("{p}/sub")), &hash));
        assert!(!is_store_path_of(Path::new("/home/u/source"), &hash));
    }

    #[test]
    fn accepted_set_adds_parent_directories() {
        let root = PathBuf::from("/r");
        let files: HashSet<PathBuf> = ["/r/a/b/c.nix", "/r/d.nix"].map(PathBuf::from).into();
        let acc = accepted_set(&root, files);
        let mut v: Vec<&str> = acc.iter().map(|p| p.to_str().unwrap()).collect();
        v.sort();
        assert_eq!(v, ["/r/a", "/r/a/b", "/r/a/b/c.nix", "/r/d.nix"]);
    }

    #[test]
    fn an_incomplete_mtime_cannot_be_validated_by_a_later_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut fp = TreeFp::new(root).unwrap();
        let child = root.join("appeared");
        fp.entry(&child, nar::FileType::Regular, true);
        let mtime = fp.newest();
        fs::write(&child, b"x").unwrap();
        sys::fs::set_times(&child, mtime + 1000, true).unwrap();
        let hash = nar::nar_hash(root).unwrap();
        for fp in [Some(fp), None] {
            let trace = Trace::enabled();
            record_path_tree(&trace, root, &hash, mtime, fp);
            assert!(!trace.is_cacheable());
        }
    }

    #[test]
    fn traced_mtime_agrees_with_the_fingerprint_when_the_root_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        sys::fs::set_times(root, 100, true).unwrap();
        let old = trace::tree_fingerprint(root, None).unwrap();
        let mut fp = Some(TreeFp::new(root).unwrap());
        sys::fs::set_times(root, 200, true).unwrap();
        let (_, _, mtime) = dump_and_max_mtime(root, &mut fp).unwrap();
        assert_eq!(fp.unwrap().finish(), Some(old));
        assert_eq!(mtime, 100);
    }

    #[rstest]
    fn max_mtime_covers_root_and_children(#[from(tree)] d: Tree) {
        let f = d.join("newest");
        fs::write(&f, b"x").unwrap();
        let later = SystemTime::now() + Duration::from_secs(1000);
        fs::OpenOptions::new()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let want = mtime_secs(&fs::metadata(&f).unwrap());
        let (hash, size, mtime) = dump_and_max_mtime(&d, &mut None).unwrap();
        assert_eq!(mtime, want);
        assert_eq!(hash, nar::nar_hash(&d).unwrap());
        assert_eq!(size, nar::nar_size(&d).unwrap());
    }
}
