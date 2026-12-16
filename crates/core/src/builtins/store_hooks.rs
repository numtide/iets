//! Evaluator-side use of the pure `store` module: copying source paths to
//! the (virtual) store, and reading a virtual store path back from the
//! local tree it was copied from, from the spool of a fetched input, or from
//! memory.
//!
//! This is the one place that maps a store path to its bytes. Everything the
//! evaluator reads for a store path goes through [`locate`]: `import`,
//! `readFile`, `readDir`, `pathExists`, `readFileType`, `hashFile`,
//! `findFile`, `storePath`, `fetchTree`, `builtins.path`, `filterSource` and
//! string coercion. A read of a file goes through [`open`], which follows the
//! links and applies the allow list of pure evaluation first. The answer is a
//! [`SrcPath`], one of:
//!
//! - the real file system;
//! - a local tree that a virtual copy stands for;
//! - a member of a fetched flake input, served out of its spool by offset
//!   (`crate::treestore`);
//! - a `toFile` text or a `.drv` that this evaluation holds in memory.
//!
//! The readers below record what they saw in the read set of the tracing
//! cache.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::mem;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;

use crate::sys::errno;
use crate::sys::{self, Beneath, EntryKind, OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::str::from_utf8;
use std::sync::Arc;

use crate::compile::canon_path;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::lint::{LintId, purity};
use crate::source::scm;
use crate::store::hash::{HashAlgo, Hasher};
use crate::store::locate::references_in;
use crate::store::nar::{
    FileType, PathFilter, TreeSink, TreeWriter, nar_hash_filtered, visit_path,
};
use crate::store::path::{StorePath, split_store_path};
use crate::store::source::{SourceOrigin, Src, SrcPath};
use crate::trace::{self, Kind, Obs};
use crate::treestore::{self, StoredTree};

/// Nix reads a copied tree from the store; iets never writes the store, so
/// a path under a store path this evaluation produced from a local tree
/// (`"${./x}"`, `builtins.path`, the flake root, a `path:` input) reads the
/// local tree instead, and a path under a fetched input reads that input's
/// spool. The content is the same by construction: the store path is the NAR
/// hash of exactly those bytes. A copied output reads its copy
/// (`crate::build::outputs`). `None` for any other path.
pub fn locate(ev: &Evaluator, path: &[u8]) -> Option<SrcPath> {
    let (at, copied) = locate_in(ev, path)?;
    // follow the links above the entry, which can lead out of the copy and
    // which no kernel follows for us
    if copied
        && let Ok(to) = resolve_links(ev, path, Follow::Ancestors, Pos::NONE)
        && to != path
    {
        return Some(locate_in(ev, &to).map_or_else(|| fs_path(&to), |(at, _)| at));
    }
    Some(at)
}

/// [`locate`] without following links, and whether the path is under a
/// copied output.
fn locate_in(ev: &Evaluator, path: &[u8]) -> Option<(SrcPath, bool)> {
    let (base, sub) = split_store_path(path)?;
    let sub = sub.strip_prefix(b"/").unwrap_or(sub);
    let base = from_utf8(base).ok()?;
    let sp = StorePath::from_base_name(base).ok()?;
    let (at, copied) = match ev.known.at(&sp) {
        Some(at) => at,
        None if base.ends_with(".drv") => (
            SrcPath {
                src: Src::Mem(ev.drv.aterm(&sp)?),
                rel: Vec::new(),
            },
            false,
        ),
        None => return None,
    };
    // a vanished entry falls back to the store, which a build has usually filled by then
    if let Src::Spool { name, .. } = &at.src
        && treestore::get(name).is_none()
    {
        return None;
    }
    Some((at.join(sub), copied))
}

/// [`locate`], else `path` itself on the real file system.
pub fn resolve(ev: &Evaluator, path: &[u8]) -> SrcPath {
    locate(ev, path).unwrap_or_else(|| SrcPath::fs(sys::path_from_internal(path), None))
}

/// Whether a confined evaluation may read `path` (eval.cc: rootFS is the
/// store behind an allow list): under a store path this evaluation added or a
/// fetch found on disk, or inside an allowed root. Always true when unconfined.
/// The project is an allow list, not a copy: a path keeps naming the checkout,
/// so positions name the file the user edits. Only a path that reaches a
/// derivation depends on where the checkout is, and `impure-path-in-drv`
/// reports it (docs/explanation/flakes-and-sources.md).
pub fn allowed(ev: &Evaluator, path: &[u8]) -> bool {
    !ev.confined()
        || ev.known.under(path).is_some()
        || ev.in_allowed_root(path)
        || allow_closures(ev, path)
}

/// What makes [`allowed`] grant a confined evaluation `path`: the store path
/// or the allowed root that `path` is in, as the start of `path`.
/// [`resolve_links`] resolves every link from there on.
#[cfg(not(target_os = "wasi"))]
pub(crate) fn grant<'a>(ev: &Evaluator, path: &'a [u8]) -> Option<&'a [u8]> {
    match ev.known.under(path) {
        Some((len, _)) => Some(&path[..len]),
        None => ev.allowed_root_of(path),
    }
}

/// primops.cc:realiseContext's `allowClosure`, done lazily: most imports
/// stay inside their output. Allows the closures of the realised outputs
/// and says whether `path` is among them. Readers wait for a running walk.
#[cold]
fn allow_closures(ev: &Evaluator, path: &[u8]) -> bool {
    let mut closures = ev.realise.closures();
    let mut todo = mem::take(&mut closures.pending);
    while let Some(p) = todo.pop() {
        if !closures.walked.insert(p.clone()) {
            continue;
        }
        // a copied output's references are the builder's, kept with the copy
        let refs = match ev.known.pulled(&p) {
            Some(pulled) => pulled.references.clone(),
            None => references_in(&p, ev.session()),
        };
        for r in refs {
            ev.known.add_on_disk(r.clone());
            // one on the builder only is walked once a read copies it,
            // which marks it realised (`paths::pull_path`)
            if ev.known.pulled(&r).is_some() || fs::symlink_metadata(r.on_disk()).is_ok() {
                todo.push(r);
            }
        }
    }
    ev.known.under(path).is_some()
}

/// [`allowed`] for the path a read of `path` reaches: a path in a root
/// by its text is followed through its links and `..` unless the kernel shows
/// it stays there. `at` is where [`located`] put it.
pub fn admits(
    ev: &Evaluator,
    at: Option<&SrcPath>,
    path: &[u8],
    mode: Follow,
    pos: Pos,
) -> EvalResult<bool> {
    if !allowed(ev, path) {
        return Ok(false);
    }
    if at.is_some() || !ev.confined() || !ev.in_allowed_root(path) {
        return Ok(true);
    }
    let beneath = ev.beneath_root(path, mode == Follow::Full);
    if beneath && !ev.trace().is_on() {
        return Ok(true);
    }
    // A successful kernel shortcut supplies no persistent proof. Under a
    // recorder, require an independently sufficient, repeatable lexical
    // grant before publishing a result that used that shortcut.
    let resolved = resolve_links(ev, path, mode, pos);
    if beneath {
        if !resolved.is_ok_and(|p| allowed(ev, &p)) {
            ev.trace().mark_uncacheable();
        }
        return Ok(true);
    }
    Ok(allowed(ev, &resolved?))
}

/// Which components a resolution follows (source-accessor.hh:SymlinkResolution).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Follow {
    /// Every component but the last: `pathExists`.
    Ancestors,
    /// Every component: `readFile`, `readDir`, `builtins.path`.
    Full,
}

/// Mirrors source-accessor.cc:resolveSymlinks. A store path this evaluation
/// made holds no bytes, so the kernel would resolve a link below it against the
/// local tree it stands for. Walking the text of the path instead puts every
/// target where the store copy would, and the tree's filter and [`allowed`]
/// judge the result. A link the filter hides, or one a pure evaluation may not
/// read, is left alone, as `maybeLstat` leaves it (filtering-source-accessor.cc).
pub fn resolve_links(ev: &Evaluator, path: &[u8], mode: Follow, pos: Pos) -> EvalResult<Vec<u8>> {
    let split = |p: &[u8], out: &mut Vec<u8>| {
        for c in p.split(|&b| b == b'/').filter(|c| !c.is_empty()).rev() {
            out.push(b'/');
            out.extend_from_slice(c);
        }
    };
    let mut todo = Vec::with_capacity(path.len());
    split(path, &mut todo);
    let mut res: Vec<u8> = Vec::with_capacity(path.len());
    let mut hops = 0u32;
    while let Some(i) = todo.iter().rposition(|&b| b == b'/') {
        match &todo[i..] {
            b"/." => {
                todo.truncate(i);
                continue;
            }
            b"/.." => {
                todo.truncate(i);
                res.truncate(res.iter().rposition(|&b| b == b'/').unwrap_or(0));
                continue;
            }
            component => res.extend_from_slice(component),
        }
        todo.truncate(i);
        if mode == Follow::Ancestors && todo.is_empty() {
            break;
        }
        if !allowed(ev, &res) {
            continue;
        }
        // the links above the last component are resolved already
        let target = match locate_in(ev, &res) {
            Some((at, _)) => at.read_link(),
            None if ev.confined() => ev.trace().read_link(&res).map_err(|e| {
                Error::boxed(
                    ErrorKind::Io,
                    format!(
                        "resolving '{}': {}",
                        String::from_utf8_lossy(&res),
                        crate::error::io_text(&e)
                    ),
                    pos,
                )
            })?,
            // Record the link, so a cached result is dropped when it changes.
            // An impure walk skips a link it cannot read. Nothing is recorded
            // for such a link, so the evaluation is not cached.
            None if ev.trace().is_on() => ev.trace().read_link(&res).unwrap_or_else(|_| {
                ev.trace().mark_uncacheable();
                fs_path(&res).read_link()
            }),
            None => fs_path(&res).read_link(),
        };
        let Some(target) = target else {
            continue;
        };
        hops += 1;
        if hops > 1024 {
            bail!(
                ErrorKind::Eval,
                pos,
                "infinite symlink recursion in path '{}'",
                String::from_utf8_lossy(path)
            );
        }
        if target.starts_with(b"/") {
            res.clear();
        } else {
            res.truncate(res.iter().rposition(|&b| b == b'/').unwrap_or(0));
        }
        split(&target, &mut todo);
    }
    if res.is_empty() {
        res.push(b'/');
    }
    Ok(res)
}

/// Where a read of `path` goes once the symlinks `mode` names are resolved,
/// and its place in the (virtual) store, `None` for one the real file system
/// answers. [`resolve_links`] runs under a store path copied from a local
/// tree, and in a pure evaluation on the real file system, where the kernel
/// would follow a link out of an allow list judged on the text of the path.
/// Elsewhere the kernel or the spool resolves as the accessor would.
pub fn located(
    ev: &Evaluator,
    path: Vec<u8>,
    mode: Follow,
    pos: Pos,
) -> EvalResult<(Vec<u8>, Option<SrcPath>)> {
    let at = locate(ev, &path);
    if !needs_link_walk(ev, at.as_ref()) {
        return Ok((path, at));
    }
    let res = resolve_links(ev, &path, mode, pos)?;
    if res == path {
        return Ok((path, at));
    }
    let at = locate(ev, &res);
    Ok((res, at))
}

/// [`located`] for a caller that already ran [`resolve_links`] on `path` to
/// obtain `resolved`, avoiding a second symlink walk.
#[cfg(not(target_os = "wasi"))]
pub(crate) fn locate_resolved(
    ev: &Evaluator,
    path: &[u8],
    resolved: &[u8],
) -> (Vec<u8>, Option<SrcPath>) {
    let at = locate(ev, path);
    if !needs_link_walk(ev, at.as_ref()) || resolved == path {
        return (path.to_vec(), at);
    }
    (resolved.to_vec(), locate(ev, resolved))
}

fn needs_link_walk(ev: &Evaluator, at: Option<&SrcPath>) -> bool {
    match at {
        Some(at) => matches!(at.src, Src::Fs { .. }),
        None => ev.confined(),
    }
}

/// `path` as a path under the root tree, when it is at or below the local
/// directory the root flake was copied from. The tree's filter then hides
/// what the copy does not hold, as it does for a read.
fn in_root_tree(ev: &Evaluator, path: &[u8]) -> Option<Vec<u8>> {
    let (sp, dir) = ev.known.root_tree()?;
    let dir = sys::path_to_internal(&dir);
    let dir: &[u8] = dir.strip_suffix(b"/").unwrap_or(&dir);
    let rest = path.strip_prefix(dir)?;
    if !rest.is_empty() && rest[0] != b'/' {
        return None;
    }
    let mut out = sp.to_full_string().into_bytes();
    out.extend_from_slice(rest);
    Some(out)
}

/// The source of a fetch that is on this machine: a `file:` URL, a `path`
/// input, a local repository. In a pure evaluation it is a read like any
/// other, so it goes through the same accessor: a path below the root
/// flake's directory reads through the root tree and its filter, every link
/// is resolved on the text of the path, and the allow list judges where that
/// ends. The path it ends at, and what holds its bytes
/// (docs/explanation/pure-eval-and-local-sources.md).
pub fn local_source(ev: &Evaluator, path: &[u8], pos: Pos) -> EvalResult<(Vec<u8>, SrcPath)> {
    if !ev.confined() {
        return Ok((path.to_vec(), fs_path(path)));
    }
    let path = canon_path(path);
    let path = in_root_tree(ev, &path).unwrap_or(path);
    open(ev, path, Follow::Full, pos)
}

/// The directory of the Git repository at `path`, which git opens in place.
/// git follows links, a `gitdir:` file, alternates and includes by itself, so
/// no check of `path` says where it reads. A confined evaluation opens only
/// the working tree that is its root: the user chose the `.git` there, and the
/// tree can hold any other one.
pub fn own_repository(ev: &Evaluator, path: &[u8], pos: Pos) -> EvalResult<PathBuf> {
    if ev.pure() {
        let (res, _) = local_source(ev, path, pos)?;
        let root = match ev.known.root_tree() {
            Some((sp, dir)) if sp.to_full_string().as_bytes() == res => Some(dir),
            _ => ev.is_allowed_root(&res).then(|| os(&res)),
        };
        // without a `.git`, git takes the root itself for a bare repository
        if let Some(dir) = root.filter(|d| d.join(".git").exists()) {
            return Ok(dir);
        }
    }
    let mut e = forbidden(ev, path, pos);
    if ev.pure() {
        let why = "a pure evaluation opens only the Git repository of its own project";
        e.hint = Some(why.into());
    }
    Err(e)
}

/// The name of the mode that refused a read, for error messages.
/// `restrict-eval` wins because `--impure` does not turn it off.
pub(crate) fn mode_name(ev: &Evaluator) -> &'static str {
    match ev.restrict_eval() {
        true => "restricted mode",
        false => "pure evaluation mode (use '--impure' to override)",
    }
}

pub fn forbidden(ev: &Evaluator, path: &[u8], pos: Pos) -> Box<Error> {
    let mode = mode_name(ev);
    let path = String::from_utf8_lossy(path);
    Error::boxed(
        ErrorKind::Eval,
        format!("access to absolute path '{path}' is forbidden in {mode}"),
        pos,
    )
}

/// `path` on the real file system, for a path [`locate`] does not answer.
pub fn fs_path(path: &[u8]) -> SrcPath {
    SrcPath::fs(sys::path_from_internal(path), None)
}

/// A located path behind the pure-eval allow list, with the error Nix's
/// `AllowListSourceAccessor` throws: what every read of a file goes through.
/// `pathExists` (false, not an error) and a `.drv` import (read through the
/// store, as Nix does) are the readers that resolve the path themselves.
pub fn check(
    ev: &Evaluator,
    at: Option<SrcPath>,
    path: &[u8],
    mode: Follow,
    pos: Pos,
) -> EvalResult<SrcPath> {
    if admits(ev, at.as_ref(), path, mode, pos)? {
        let at = at.unwrap_or_else(|| fs_path(path));
        if at.hidden()
            && let Some(e) = untracked(&at, pos)
        {
            return Err(e);
        }
        return Ok(at);
    }
    Err(forbidden(ev, path, pos))
}

/// Where a read of `path` ends ([`located`]), behind the allow list
/// ([`check`]). The bytes are those of the [`SrcPath`]: another read of `path`
/// could follow a link to a file that was not checked.
pub fn open(
    ev: &Evaluator,
    path: Vec<u8>,
    mode: Follow,
    pos: Pos,
) -> EvalResult<(Vec<u8>, SrcPath)> {
    let (path, at) = located(ev, path, mode, pos)?;
    let at = check(ev, at, &path, mode, pos)?;
    Ok((path, at))
}

/// [`open`] of `name` in a directory where a walk ended ([`located`]). In a
/// confined evaluation the parts of `dir` are no links and have passed the
/// check, so only the last one is looked at.
pub fn open_child(ev: &Evaluator, dir: Vec<u8>, name: &[u8], pos: Pos) -> EvalResult<Vec<u8>> {
    let path = [&dir, b"/".as_slice(), name].concat();
    let at = locate(ev, &path);
    let is_link = match &at {
        Some(at) => at.read_link().is_some(),
        None => ev.confined() && !matches!(ev.trace().read_link(&path), Ok(None)),
    };
    if is_link {
        return Ok(open(ev, path, Follow::Full, pos)?.0);
    }
    if at.is_some() {
        check(ev, at, &path, Follow::Full, pos)?;
    }
    Ok(path)
}

/// Where `path` leads and whether something is there, `None` when the
/// evaluation may not ask. It may ask for a directory above an allowed path,
/// as in Nix, but not read it.
pub fn probe(ev: &Evaluator, path: Vec<u8>, pos: Pos) -> EvalResult<(Vec<u8>, Option<bool>)> {
    let (path, at) = located(ev, path, Follow::Full, pos)?;
    if !admits(ev, at.as_ref(), &path, Follow::Full, pos)? && !ev.above_allowed(&path) {
        return Ok((path, None));
    }
    let at = at.unwrap_or_else(|| fs_path(&path));
    Ok((path, Some(at.stat(ev, true).is_ok())))
}

/// git.cc:makeNotAllowedError, in Nix's words: a path on disk that a
/// working tree leaves out because its SCM does not track it.
fn untracked(at: &SrcPath, pos: Pos) -> Option<Box<Error>> {
    let Src::Fs { root, .. } = &at.src else {
        return None;
    };
    let rel = OsStr::from_bytes(&at.rel);
    let scm = scm::at(root)?;
    if fs::symlink_metadata(root.join(rel)).is_err() {
        return None;
    }
    let add = scm.untracked(root, rel)?;
    let (rel, root) = (String::from_utf8_lossy(&at.rel), root.display());
    let msg = format!(
        "Path '{rel}' in the repository \"{root}\" is not tracked by {}.\n\n\
         To make it visible to Nix, run:\n\n{add}",
        scm.title()
    );
    let mut e = Error::new(ErrorKind::Io, msg, pos);
    e.hint = Some(format!("run '{add}'"));
    Some(Box::new(e))
}

/// Copying a [`Src::Mem`] path again would need a source origin that
/// uploads a NAR from memory. It is refused instead, so classic mode
/// fall back to nix.
pub fn recopy_unsupported(path: &[u8], pos: Pos) -> Box<Error> {
    Error::boxed(
        ErrorKind::Unsupported,
        format!(
            "copying '{}' to the store again is not supported",
            String::from_utf8_lossy(path)
        ),
        pos,
    )
}

/// [`SrcPath::stat`] of `path`, `Missing` for any error.
pub fn stat(ev: &Evaluator, path: &[u8], follow: bool) -> Kind {
    resolve(ev, path).stat(ev, follow).unwrap_or(Kind::Missing)
}

/// What a [`SrcPath`] opens.
pub enum At<'a> {
    Disk(Vec<u8>),
    Spool(Arc<StoredTree>, &'a str),
    Mem(&'a [u8]),
}

/// A failed read: the verb Nix names the failed step with, and the error.
pub type Failed = (&'static str, io::Error);

/// A regular file on disk as one open saw it: its path, its metadata, the
/// stamp `sys::fs::opened_stamp` took from the descriptor, and the trust
/// cutoff taken before the open.
pub(crate) struct DiskFile {
    pub path: Vec<u8>,
    pub meta: fs::Metadata,
    pub stamp: Option<((u64, u64), i64)>,
    pub stable_before: i64,
    pub hash: Option<trace::Digest32>,
}

#[cfg(not(target_os = "wasi"))]
impl DiskFile {
    /// Builds a traced file observation when `bytes` matches the opened size,
    /// reusing the digest if tracing already hashed the file.
    pub(crate) fn file_obs(&self, bytes: &[u8]) -> Option<Obs> {
        (self.meta.is_file() && bytes.len() as u64 == self.meta.len()).then(|| {
            let hash = self.hash.unwrap_or_else(|| trace::sha256(bytes));
            self.obs(hash)
        })
    }

    /// Reads and traces an already-opened regular disk file from
    /// [`SrcPath::open_disk_file`].
    pub(crate) fn read_opened(
        mut self,
        ev: &Evaluator,
        file: &fs::File,
    ) -> Result<(Vec<u8>, Self), Failed> {
        let len = self.meta.len();
        let (bytes, hash) = ev
            .trace()
            .read_with_stamp(&self.path, file, &self.meta, Some(self.stamp), |f| {
                read_disk(f, len, true)
            })
            .map_err(|e| read_failure(e, file, &self.path))?;
        self.hash = hash;
        Ok((bytes, self))
    }

    /// The observation of this file with bytes that hashed to `hash`.
    pub(crate) fn obs(&self, hash: trace::Digest32) -> Obs {
        let path = sys::from_native(&self.path);
        trace::opened_file_obs(&path, &self.meta, hash, self.stamp, self.stable_before)
    }
}

/// Result of [`SrcPath::read_file_into_capped`].
#[cfg(not(target_os = "wasi"))]
pub(crate) enum ReadInto {
    /// Bytes were written directly into the caller's `dst[..len]`.
    Inline(usize, Option<DiskFile>),
    /// File exceeded `dst.len()`; `dst` is untouched and bytes are returned.
    Staged(Vec<u8>, Option<DiskFile>),
}

/// File bytes, and the file on disk they came from (`None` for a tree member
/// or bytes in memory).
pub(crate) type ReadWithMeta = (Vec<u8>, Option<DiskFile>);

fn entry_file_type(k: EntryKind) -> FileType {
    match k {
        EntryKind::Regular => FileType::Regular,
        EntryKind::Directory => FileType::Directory,
        EntryKind::Symlink => FileType::Symlink,
        EntryKind::Other => FileType::Unknown,
    }
}

/// Directory entries returned by [`SrcPath::read_dir`].
pub(crate) type DirEntries = Vec<(Vec<u8>, FileType)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadMode {
    FileBuiltin,
    Import,
    Transport,
}

const STAT: &str = "getting status of";
const READ: &str = "reading file";

fn os(p: &[u8]) -> PathBuf {
    sys::path_from_internal(p)
}

fn open_disk_for_read(
    p: &[u8],
    regular_only: bool,
    beneath: Option<&Beneath>,
) -> Result<(fs::File, fs::Metadata), Failed> {
    let f = match beneath {
        Some(b) => b.open_regular(),
        None if regular_only => {
            let path = os(p);
            // Reject devices before opening them. A replacement may have a different type.
            if !fs::metadata(&path).map_err(|e| (STAT, e))?.is_file() {
                return Err((STAT, errno::is_a_directory()));
            }
            sys::fs::open_nonblocking(&path)
        }
        None => fs::File::open(os(p)),
    }
    .map_err(|e| (READ, e))?;
    let meta = f.metadata().map_err(|e| (STAT, e))?;
    if regular_only && !meta.is_file() {
        return Err((STAT, errno::is_a_directory()));
    }
    Ok((f, meta))
}

fn read_spool(
    ev: &Evaluator,
    tree: &Arc<StoredTree>,
    name: &str,
    rel: &[u8],
    max_bytes: Option<usize>,
) -> Result<Option<Vec<u8>>, Failed> {
    // the member's size is in the index: one over the cap is not copied out
    if max_bytes.is_some_and(|cap| tree.file_size(rel).is_some_and(|n| n > cap as u64)) {
        treestore::record(ev, tree, name);
        return Ok(None);
    }
    match tree.read(rel) {
        // the type of the member is what the stat would have said
        Err(e) if e.kind() == io::ErrorKind::NotFound || errno::is_directory(&e) => Err((STAT, e)),
        Ok(b) => {
            treestore::record(ev, tree, name);
            Ok(Some(b))
        }
        Err(e) => Err((READ, e)),
    }
}

fn read_disk(file: impl Read, size: u64, sized: bool) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(if sized { size } else { u64::MAX })
        .read_to_end(&mut bytes)?;
    if sized && (bytes.len() as u64) < size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}

fn read_failure(error: io::Error, file: &fs::File, name: &[u8]) -> Failed {
    if error.kind() != io::ErrorKind::UnexpectedEof {
        return (READ, error);
    }
    #[cfg(target_os = "linux")]
    let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()));
    #[cfg(not(target_os = "linux"))]
    let path = {
        let _ = file;
        sys::fs::canonicalize(&os(name))
    };
    let path = path.unwrap_or_else(|_| os(name));
    let message = format!("unexpected end-of-file reading from {path:?}");
    (READ, io::Error::new(error.kind(), message))
}

fn enoent() -> io::Error {
    errno::not_found()
}

/// `strerror(ENOENT)` alone, the text `import`'s stat has always carried (no
/// Rust " (os error 2)" suffix).
fn missing() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "No such file or directory")
}

fn below(root: &Path, rel: &[u8]) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(OsStr::from_bytes(rel))
    }
}

impl SrcPath {
    /// The path on disk, for [`Src::Fs`].
    pub fn local(&self) -> Option<PathBuf> {
        let Src::Fs { root, .. } = &self.src else {
            return None;
        };
        Some(below(root, &self.rel))
    }

    fn filter(&self) -> Option<&HashSet<PathBuf>> {
        match &self.src {
            Src::Fs { accepted, .. } | Src::Spool { accepted, .. } => accepted.as_deref(),
            Src::Mem(_) => None,
        }
    }

    /// Whether the tree's filter kept `p`: a path on disk, or a member's
    /// path in its spool.
    pub fn accepts(&self, p: &Path) -> bool {
        self.filter().is_none_or(|accepted| accepted.contains(p))
    }

    /// Where a spool dump names this path: `/` plus its path in the entry.
    pub fn in_spool(&self) -> PathBuf {
        below(Path::new("/"), &self.rel)
    }

    /// `None` when the store copy has no such entry: the tree's filter left
    /// it out, or it lies below a file in memory.
    pub fn at(&self) -> Option<At<'_>> {
        match &self.src {
            Src::Fs { .. } => {
                let p = self.local()?;
                (self.rel.is_empty() || self.accepts(&p))
                    .then(|| At::Disk(sys::path_to_internal(&p)))
            }
            Src::Spool { name, accepted, .. } => {
                if matches!(accepted, Some(paths) if !paths.contains(&self.in_spool())) {
                    return None;
                }
                Some(At::Spool(treestore::get(name)?, name))
            }
            Src::Mem(b) => self.rel.is_empty().then_some(At::Mem(b)),
        }
    }

    pub fn hidden(&self) -> bool {
        self.at().is_none()
    }

    /// A symlink's target, `None` for anything else and for an entry the
    /// tree's filter hides. The tree's own observation covers every target in
    /// it, so nothing is recorded. A spool member is never one: the entry
    /// resolves its own links ([`crate::fetch::spool`]).
    pub fn read_link(&self) -> Option<Vec<u8>> {
        match self.at()? {
            At::Disk(p) => Some(sys::path_to_internal(&fs::read_link(os(&p)).ok()?)),
            At::Spool(..) | At::Mem(_) => None,
        }
    }

    /// `stat`, or `lstat` unless `follow`, recorded in the read set.
    pub fn stat(&self, ev: &Evaluator, follow: bool) -> io::Result<Kind> {
        self.stat_with_obs(ev, follow, false, None).0
    }

    /// With `beneath`, the stat on disk goes there and nowhere a link leads.
    pub(crate) fn stat_with_obs(
        &self,
        ev: &Evaluator,
        follow: bool,
        want_obs: bool,
        beneath: Option<&Beneath>,
    ) -> (io::Result<Kind>, Option<Obs>) {
        let Some(at) = self.at() else {
            return (Err(missing()), None);
        };
        match at {
            At::Disk(p) => {
                let r = match beneath {
                    Some(b) => b.stat(follow).map(|k| trace::nar_kind(entry_file_type(k))),
                    None => trace::stat_metadata(&os(&p), follow)
                        .map(|m| Kind::of_file_type(&m.file_type())),
                };
                let observed = Kind::observed_kind(r.as_ref().copied());
                let kind = ev.trace().record_kind(&p, follow, observed);
                let obs = want_obs.then(|| Obs::Stat {
                    path: sys::from_native(&p).into_owned(),
                    follow,
                    kind,
                });
                (r.map(|_| kind), obs)
            }
            At::Spool(tree, name) => {
                treestore::record(ev, &tree, name);
                let res = tree
                    .stat(&self.rel, follow)
                    .map(trace::nar_kind)
                    .ok_or_else(missing);
                (res, None)
            }
            At::Mem(_) => (Ok(Kind::Regular), None),
        }
    }

    /// `import`'s stat: whether `/default.nix` is appended. A regular file on
    /// disk records nothing: its `File` observation checks the type.
    pub fn is_dir(&self, ev: &Evaluator) -> io::Result<bool> {
        if let Some(At::Disk(p)) = self.at() {
            let dir = fs::metadata(os(&p))?.is_dir();
            if dir {
                ev.trace().stat(&p, true, Kind::Directory);
            }
            return Ok(dir);
        }
        Ok(self.stat(ev, true)? == Kind::Directory)
    }

    /// A sized Nix source read requires exactly `st_size` bytes. A raw
    /// transport read streams to the end.
    pub fn read(&self, ev: &Evaluator, sized: bool) -> Result<Vec<u8>, Failed> {
        self.read_with(
            ev,
            if sized {
                ReadMode::FileBuiltin
            } else {
                ReadMode::Transport
            },
        )
    }

    /// Opens a regular file on disk once for its stamp, returning the open
    /// handle alongside [`DiskFile`] so a cache miss reads without reopening.
    /// A FIFO or a device is never opened, as `readFile` opens none.
    #[cfg(not(target_os = "wasi"))]
    pub(crate) fn open_disk_file(&self) -> Option<(fs::File, DiskFile)> {
        match self.at()? {
            At::Disk(p) => {
                let path = os(&p);
                if !fs::metadata(&path).ok()?.is_file() {
                    return None;
                }
                let stable_before = trace::stable_before();
                let f = sys::fs::open_nonblocking(&path).ok()?;
                let meta = f.metadata().ok()?;
                let stamp = sys::fs::opened_stamp(&f, &meta).ok();
                meta.is_file().then_some((
                    f,
                    DiskFile {
                        path: p,
                        meta,
                        stamp,
                        stable_before,
                        hash: None,
                    },
                ))
            }
            At::Spool(_, _) | At::Mem(_) => None,
        }
    }

    /// `read(ev, true)`, with the path and metadata of the file the bytes
    /// came from when it is on disk. One open serves both, so they describe
    /// the same file even if a link on the path changes meanwhile.
    #[cfg(not(target_os = "wasi"))]
    pub(crate) fn read_file_with_meta(&self, ev: &Evaluator) -> Result<ReadWithMeta, Failed> {
        self.read_with_meta(ev, ReadMode::FileBuiltin, true)
    }

    /// Reads a regular file with metadata in one open directly into `dst` when
    /// it fits, avoiding an intermediate `Vec` and copy. Returns `Ok(None)`
    /// without reading when the file exceeds `max_bytes`. With `beneath`, the
    /// open on disk goes there and nowhere a link leads.
    #[cfg(not(target_os = "wasi"))]
    pub(crate) fn read_file_into_capped(
        &self,
        ev: &Evaluator,
        dst: &mut [u8],
        max_bytes: usize,
        want_meta: bool,
        beneath: Option<&Beneath>,
    ) -> Result<Option<ReadInto>, Failed> {
        match self.at().ok_or((STAT, enoent()))? {
            At::Disk(p) => {
                let stable_before = if want_meta { trace::stable_before() } else { 0 };
                let (f, meta) = open_disk_for_read(&p, true, beneath)?;
                if meta.len() > max_bytes as u64 {
                    return Ok(None);
                }
                let len = meta.len() as usize;
                let need_stamp = want_meta || ev.trace().is_on();
                let stamp = need_stamp.then(|| sys::fs::opened_stamp(&f, &meta).ok());
                if len <= dst.len() {
                    (&f).read_exact(&mut dst[..len])
                        .map_err(|e| read_failure(e, &f, &p))?;
                    let hash = ev
                        .trace()
                        .record_bytes(&p, &meta, &dst[..len], stamp.flatten());
                    let disk = want_meta.then(|| DiskFile {
                        path: p,
                        meta,
                        stamp: stamp.flatten(),
                        stable_before,
                        hash,
                    });
                    return Ok(Some(ReadInto::Inline(len, disk)));
                }
                let (bytes, hash) = (ev.trace())
                    .read_with_stamp(&p, &f, &meta, stamp, |f| read_disk(f, meta.len(), true))
                    .map_err(|e| read_failure(e, &f, &p))?;
                let disk = want_meta.then(|| DiskFile {
                    path: p,
                    meta,
                    stamp: stamp.flatten(),
                    stable_before,
                    hash,
                });
                Ok(Some(ReadInto::Staged(bytes, disk)))
            }
            At::Mem(b) => {
                if b.len() > max_bytes {
                    return Ok(None);
                }
                if b.len() <= dst.len() {
                    dst[..b.len()].copy_from_slice(b);
                    Ok(Some(ReadInto::Inline(b.len(), None)))
                } else {
                    Ok(Some(ReadInto::Staged(b.to_vec(), None)))
                }
            }
            At::Spool(tree, name) => {
                let Some(bytes) = read_spool(ev, &tree, name, &self.rel, Some(max_bytes))? else {
                    return Ok(None);
                };
                if bytes.len() <= dst.len() {
                    dst[..bytes.len()].copy_from_slice(&bytes);
                    Ok(Some(ReadInto::Inline(bytes.len(), None)))
                } else {
                    Ok(Some(ReadInto::Staged(bytes, None)))
                }
            }
        }
    }

    pub(crate) fn read_import(&self, ev: &Evaluator) -> Result<Vec<u8>, Failed> {
        self.read_with(ev, ReadMode::Import)
    }

    fn read_with(&self, ev: &Evaluator, mode: ReadMode) -> Result<Vec<u8>, Failed> {
        self.read_with_meta(ev, mode, false).map(|(bytes, _)| bytes)
    }

    fn read_with_meta(
        &self,
        ev: &Evaluator,
        mode: ReadMode,
        want_meta: bool,
    ) -> Result<ReadWithMeta, Failed> {
        let sized = mode == ReadMode::FileBuiltin;
        match self.at().ok_or((STAT, enoent()))? {
            At::Disk(p) => {
                // before the open: a write in the tick of the stamp stays untrusted
                let stable_before = if want_meta { trace::stable_before() } else { 0 };
                let (f, meta) = open_disk_for_read(&p, sized, None)?;
                // Imports can also read streams, including completion's FIFO.
                let sized = sized || mode == ReadMode::Import && meta.is_file();
                // the stamp is the trace's: from the descriptor, before the read
                let stamp = want_meta.then(|| sys::fs::opened_stamp(&f, &meta).ok());
                let (bytes, hash) = (ev.trace())
                    .read_with_stamp(&p, &f, &meta, stamp, |f| read_disk(f, meta.len(), sized))
                    .map_err(|e| read_failure(e, &f, &p))?;
                let disk = stamp.map(|stamp| DiskFile {
                    path: p,
                    meta,
                    stamp,
                    stable_before,
                    hash,
                });
                Ok((bytes, disk))
            }
            At::Spool(tree, name) => {
                let bytes = read_spool(ev, &tree, name, &self.rel, None)?
                    .expect("uncapped spool read cannot exceed limit");
                Ok((bytes, None))
            }
            At::Mem(b) => Ok((b.to_vec(), None)),
        }
    }

    /// A directory's entries, recorded in the read set; `ENOTDIR` for
    /// anything else. The listing hides entries the tree's filter left out
    /// (untracked files of a git tree); the `Dir` observation keeps the full
    /// listing, the one validation can re-read.
    pub fn read_dir(&self, ev: &Evaluator) -> Result<Vec<(Vec<u8>, FileType)>, Failed> {
        match self.read_dir_with_obs(ev, false, None, None)? {
            Some((entries, _)) => Ok(entries),
            None => unreachable!("an unbounded listing cannot exceed a limit"),
        }
    }

    /// [`Self::read_dir`], with the `Dir` observation when `want_obs`. With
    /// `budget = Some((max_bytes, entry_overhead))`, returns `Ok(None)` once
    /// kept entries exceed `max_bytes`, counting `name.len() + entry_overhead`
    /// per entry. A directory on disk is not read past that point and records
    /// nothing. With `beneath`, the listing on disk is of that directory.
    pub(crate) fn read_dir_with_obs(
        &self,
        ev: &Evaluator,
        want_obs: bool,
        budget: Option<(usize, usize)>,
        beneath: Option<&Beneath>,
    ) -> Result<Option<(DirEntries, Option<Obs>)>, Failed> {
        let filter = self.filter();
        let notdir = || (STAT, errno::not_a_directory());
        let mut used = 0usize;
        let mut over = |name: &[u8]| {
            let Some((cap, overhead)) = budget else {
                return false;
            };
            used = used.saturating_add(name.len().saturating_add(overhead));
            used > cap
        };
        match self.at().ok_or((STAT, enoent()))? {
            At::Disk(p) => {
                let dir = os(&p);
                let opening = |e| ("opening directory", e);
                let mut out = Vec::new();
                let mut listing = Vec::new();
                let record_obs = want_obs || ev.trace().is_on();
                let mut push = |name: Vec<u8>, t: FileType| -> bool {
                    if record_obs {
                        listing.push((name.clone(), trace::nar_kind(t)));
                    }
                    let path = || dir.join(OsStr::from_bytes(&name));
                    if filter.is_none_or(|accepted| accepted.contains(&path())) {
                        if over(&name) {
                            return false;
                        }
                        out.push((name, t));
                    }
                    true
                };
                match beneath {
                    Some(b) => {
                        for e in b.read_dir().map_err(opening)? {
                            let (name, t) = e.map_err(|e| ("reading directory", e))?;
                            if !push(name, entry_file_type(t)) {
                                return Ok(None);
                            }
                        }
                    }
                    None => {
                        for e in fs::read_dir(&dir).map_err(opening)? {
                            let e = e.map_err(|e| ("reading directory", e))?;
                            let t = FileType::of(e.file_type().map_err(|e| (STAT, e))?);
                            if !push(e.file_name().into_vec(), t) {
                                return Ok(None);
                            }
                        }
                    }
                }
                let obs = if record_obs {
                    let o = Obs::Dir {
                        path: p,
                        hash: trace::dir_listing_hash(&mut listing),
                    };
                    match (ev.trace().is_on(), want_obs) {
                        (true, true) => {
                            ev.trace().record(o.clone());
                            Some(o)
                        }
                        (true, false) => {
                            ev.trace().record(o);
                            None
                        }
                        (false, true) => Some(o),
                        (false, false) => None,
                    }
                } else {
                    None
                };
                Ok(Some((out, obs)))
            }
            At::Spool(tree, name) => {
                let entries = tree.list(&self.rel).map_err(|e| (STAT, e))?;
                treestore::record(ev, &tree, name);
                let out: DirEntries = match filter {
                    None => entries,
                    Some(accepted) => {
                        let here = self.in_spool();
                        entries
                            .into_iter()
                            .filter(|(n, _)| accepted.contains(&here.join(OsStr::from_bytes(n))))
                            .collect()
                    }
                };
                if out.iter().any(|(n, _)| over(n)) {
                    return Ok(None);
                }
                Ok(Some((out, None)))
            }
            At::Mem(_) => Err(notdir()),
        }
    }

    /// The NAR of this path, `filter` asked about every entry below it: on
    /// disk under its path on disk, in a spool under `/`. The tree's own
    /// filter is the caller's to apply ([`SrcPath::accepts`]), because a dump
    /// that records the tree must see what the filter hides.
    pub fn dump(&self, sink: &mut dyn io::Write, filter: &mut PathFilter<'_>) -> io::Result<()> {
        let mut w = TreeWriter::new(sink);
        w.header()?;
        self.visit_filtered(&mut w, filter)?;
        w.flush()
    }

    /// The NAR of the store copy: under the tree's own filter.
    pub fn nar(&self, sink: &mut dyn io::Write) -> io::Result<()> {
        self.dump(sink, &mut |p, _| self.accepts(p))
    }

    /// Walks the store copy in canonical NAR order under the tree's own filter.
    pub fn visit<S: TreeSink>(&self, sink: &mut S) -> io::Result<()> {
        self.visit_filtered(sink, &mut |p, _| self.accepts(p))
    }

    fn visit_filtered<S: TreeSink>(
        &self,
        sink: &mut S,
        filter: &mut PathFilter<'_>,
    ) -> io::Result<()> {
        match &self.src {
            Src::Fs { root, .. } => visit_path(&below(root, &self.rel), sink, filter),
            Src::Spool { name, .. } => treestore::get(name)
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "the input store no longer holds '{name}'; evaluate again to fetch it"
                    ))
                })?
                .visit(&self.rel, &self.in_spool(), sink, filter),
            Src::Mem(b) => {
                let len = u64::try_from(b.len())
                    .map_err(|_| io::Error::other("in-memory source exceeds u64 length"))?;
                sink.regular(false, len, &mut b.as_slice())
            }
        }
    }
}

/// Store path a source path would get when copied (`"${./foo}"`). Nothing
/// is written; the NAR hash is what `fetchToStore` would compute.
pub fn copy_path_to_store(
    ev: &mut Evaluator,
    path: &'static [u8],
    pos: Pos,
) -> EvalResult<&'static [u8]> {
    if let Some(sp) = ev.src_to_store.get(path) {
        return Ok(sp);
    }
    // the entry is copied as it is, a link included, from where the links
    // above it lead, under a copied tree too
    let (_, at) = open(ev, path.to_vec(), Follow::Ancestors, pos)?;
    let copy_err = |e: io::Error| {
        Error::boxed(
            ErrorKind::Io,
            format!(
                "copying '{}' to the store: {}",
                String::from_utf8_lossy(path),
                e
            ),
            pos,
        )
    };
    let name = Path::new(OsStr::from_bytes(path))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "source".into());
    let fixed = |hash| {
        treestore::store_path(&name, hash)
            .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))
    };
    let (sp, origin, hash, nar_size) = match at.at() {
        None => return Err(copy_err(enoent())),
        Some(At::Mem(_)) => return Err(recopy_unsupported(path, pos)),
        // the top is a store path, which fetchToStore copies again under its
        // base name, as it does once the tree is on disk
        Some(At::Spool(tree, base))
            if at.rel.is_empty() && matches!(at.src, Src::Spool { accepted: None, .. }) =>
        {
            treestore::record(ev, &tree, base);
            let hash = tree.nar_hash();
            (fixed(&hash)?, at.clone(), hash, tree.nar_size())
        }
        Some(At::Spool(tree, base)) => {
            treestore::record(ev, &tree, base);
            let mut h = Hasher::new(HashAlgo::Sha256);
            at.nar(&mut h).map_err(copy_err)?;
            let size = h.bytes_written();
            let hash = h.finish();
            (fixed(&hash)?, at.clone(), hash, size)
        }
        Some(At::Disk(local)) => {
            let local = os(&local);
            let accepted = match &at.src {
                Src::Fs { accepted, .. } => accepted.clone(),
                _ => None,
            };
            // a plain local directory, not a tree the flake machinery filtered
            if ev.lint_on(LintId::DirCopyUnfiltered)
                && accepted.is_none()
                && !ev.is_store_path_text(path)
                && ev.trace().stat_now(local.as_os_str().as_bytes(), true) == Kind::Directory
            {
                purity::dir_copy_unfiltered(ev, path, pos)?;
            }
            let git_lint = ev.lint_on(LintId::GitInSource);
            let mut saw_git = false;
            let mut fp = ev.trace().fp(&local);
            let mut filter = |p: &Path, t: FileType| {
                let keep = at.accepts(p);
                if let Some(fp) = &mut fp {
                    fp.entry(p, t, keep);
                }
                if keep && git_lint && is_git_entry(&local, p) {
                    saw_git = true;
                }
                keep
            };
            let (hash, nar_size) =
                nar_hash_filtered(&local, HashAlgo::Sha256, &mut filter).map_err(copy_err)?;
            let digest = trace::hash_to_digest(&hash);
            match accepted.as_deref() {
                Some(set) => ev.trace().tree_external(&local, digest, set, fp),
                None => ev.trace().tree(&local, digest, None, fp),
            }
            if saw_git {
                purity::git_in_source(ev, path, pos)?;
            }
            purity::large_source_copy(ev, path, nar_size, pos)?;
            (fixed(&hash)?, SrcPath::fs(local, accepted), hash, nar_size)
        }
    };
    let full = ev.arena.alloc_bytes(sp.to_full_string().as_bytes());
    ev.note_store_add(&sp, "tree", nar_size, &origin, pos);
    let origin_on_disk = origin.local().is_some();
    let o = SourceOrigin::tree(origin, hash, nar_size);
    if origin_on_disk {
        ev.known.add_copy(sp, o);
    } else {
        ev.known.add(sp, o);
    }
    // A cache hit can immediately read through the virtual store path.
    ev.src_to_store.insert(path.to_vec(), full);
    Ok(full)
}

/// `p` is the `.git` entry at the top of the tree rooted at `root`.
pub fn is_git_entry(root: &Path, p: &Path) -> bool {
    p.file_name().is_some_and(|n| n == ".git") && p.parent() == Some(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::eval::EvalConfig;
    use crate::store::hash::Hash;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn a_capped_listing_stops_before_it_records_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["aa", "bb", "cc"] {
            fs::write(dir.path().join(name), b"").unwrap();
        }
        let ev = EvalConfig::new().trace(true).build();
        let source = SrcPath::fs(dir.path(), None);
        // each entry counts its name and two bytes
        assert!(
            source
                .read_dir_with_obs(&ev, true, Some((11, 2)), None)
                .unwrap()
                .is_none()
        );
        assert_eq!(ev.trace().take(), vec![]);
        let (entries, obs) = source
            .read_dir_with_obs(&ev, true, Some((12, 2)), None)
            .unwrap()
            .unwrap();
        assert_eq!(entries.len(), 3);
        assert!(matches!(obs, Some(Obs::Dir { .. })));
    }

    #[test]
    fn filtered_directory_observes_the_full_listing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("keep"), b"a").unwrap();
        fs::write(dir.path().join("hide"), b"b").unwrap();
        let ev = EvalConfig::new().trace(true).build();
        let source = SrcPath::fs(
            dir.path(),
            Some(Arc::new(HashSet::from([dir.path().join("keep")]))),
        );
        assert_eq!(
            source.read_dir(&ev).unwrap(),
            vec![(b"keep".to_vec(), FileType::Regular)]
        );
        assert_eq!(
            ev.trace().take(),
            vec![Obs::Dir {
                path: sys::path_to_internal(dir.path()),
                hash: trace::dir_hash(dir.path(), &mut trace::DirBuf::default()).unwrap(),
            }]
        );
    }

    #[test]
    fn virtual_tree_reads_go_to_the_local_files() {
        let ev = Evaluator::new();
        let root = PathBuf::from("/r");
        let sp = StorePath::parse("/nix/store/z4wkdlk69gck09s64a8ghpn6h7bxhkyy-source").unwrap();
        let accepted: HashSet<PathBuf> = ["/r/flake.nix", "/r/a", "/r/a/b.nix"]
            .map(PathBuf::from)
            .into();
        ev.known.add(
            sp.clone(),
            SourceOrigin::tree(
                SrcPath::fs(root, Some(Arc::new(accepted))),
                Hash::from_bytes(HashAlgo::Sha256, &[0u8; 32]).unwrap(),
                0,
            ),
        );
        let on_disk = |p: &[u8]| match resolve(&ev, p).at() {
            Some(At::Disk(p)) => Some(p),
            _ => None,
        };
        let full = sp.to_full_string();
        assert_eq!(on_disk(full.as_bytes()).unwrap(), b"/r");
        assert_eq!(
            on_disk(format!("{full}/a/b.nix").as_bytes()).unwrap(),
            b"/r/a/b.nix"
        );
        assert!(on_disk(format!("{full}/untracked").as_bytes()).is_none());
        assert!(on_disk(format!("{full}/.git/HEAD").as_bytes()).is_none());
        let other = b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-other/x";
        assert_eq!(on_disk(other).unwrap(), other);
        assert_eq!(on_disk(b"/etc/passwd").unwrap(), b"/etc/passwd");
        assert!(locate(&ev, b"/nix/store/not-a-store-path").is_none());
    }

    #[test]
    fn a_copy_cache_hit_requires_a_registered_origin() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("source");
        fs::write(&file, b"copied bytes").unwrap();
        let mut writer = Evaluator::new();
        let path = writer.arena.alloc_bytes(&sys::path_to_internal(&file));
        let mut reader = writer.clone();
        let full = copy_path_to_store(&mut writer, path, Pos::NONE).unwrap();
        assert_eq!(
            copy_path_to_store(&mut reader, path, Pos::NONE).unwrap(),
            full
        );
        assert_eq!(reader.nr_store_adds, 0);
        assert_eq!(
            resolve(&reader, full).read(&reader, true).unwrap(),
            b"copied bytes"
        );

        // Make registration fail at its lock on a fresh pair of evaluators.
        let mut writer = Evaluator::new();
        let mut reader = writer.clone();
        let known = writer.known.clone();
        catch_unwind(AssertUnwindSafe(|| {
            let _guard = known.lock();
            panic!("poison the origin index");
        }))
        .unwrap_err();
        assert!(
            catch_unwind(AssertUnwindSafe(|| copy_path_to_store(
                &mut writer,
                path,
                Pos::NONE
            )))
            .is_err()
        );
        assert_eq!(writer.nr_store_adds, 1, "the copy reached registration");
        // A miss must now report the missing source. An early cache publication
        // would let the cloned reader return the store path despite the failure.
        fs::remove_file(file).unwrap();
        assert!(copy_path_to_store(&mut reader, path, Pos::NONE).is_err());
    }

    #[test]
    fn a_relative_path_inside_an_entry_joins_once() {
        let rel = |rel: &[u8], sub: &[u8]| SrcPath::spool("x", rel).join(sub).rel;
        assert_eq!(rel(b"", b""), b"");
        assert_eq!(rel(b"lib", b""), b"lib");
        assert_eq!(rel(b"", b"lib"), b"lib");
        assert_eq!(rel(b"lib", b"x.nix"), b"lib/x.nix");
    }

    #[test]
    fn sized_source_reads_require_the_reported_byte_count() {
        let src = b"42".as_slice();
        let read = |size| read_disk(src, size, true);
        assert_eq!(read(3).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(read(2).unwrap(), src);
        assert_eq!(read(1).unwrap(), b"4");
        assert!(read(0).unwrap().is_empty());
        assert_eq!(read_disk(src, 0, false).unwrap(), src);
    }
}
