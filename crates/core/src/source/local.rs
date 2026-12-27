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
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, io, mem, thread};

use super::scm::{self, Commit, Entry, Scm, Snapshot, git};
use super::{AttrVal, Attrs, Tree, store_commit};
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos};
use crate::store::hash::{Hash, HashAlgo};
use crate::store::nar;
use crate::store::path::StorePath;
use crate::store::source::{SourceOrigin, SrcPath};
use crate::trace::{self, Kind, Trace, TreeFp};
use crate::treestore;
use crate::{fetch, session};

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
pub fn accepted_set(root: &Path, files: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    let mut acc = HashSet::with_capacity(files.len() * 2);
    for f in files {
        let mut p = f.as_path();
        while p != root && acc.insert(p.to_path_buf()) {
            match p.parent() {
                Some(q) => p = q,
                None => break,
            }
        }
    }
    acc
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

/// What a tree of a revision holds at the path of a submodule.
#[derive(Clone, Copy)]
pub enum Submodules<'a> {
    /// An empty directory.
    Skip,
    /// The submodule, fetched from its URL. `r#ref` is the ref the commit
    /// was asked by, for a `branch = .`. The URL may name this machine only
    /// when `local_ok`.
    Fetch { r#ref: &'a str, local_ok: bool },
    /// The submodule, read from the Git directory that `git submodule` keeps
    /// for it in the repository. Nothing is fetched.
    Local,
}

/// The tree of `rev` in the repository at `root`
/// (git.cc:getAccessorFromCommit), under the store `name`, without what
/// `Scm::export_ignored` drops when `export` is set, with the submodules
/// as `submodules` says. With `lfs`, LFS files hold their objects. `None`
/// when the repository has not got the revision.
#[allow(clippy::too_many_arguments)]
pub fn commit_tree(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    rev: &str,
    name: &str,
    export: bool,
    submodules: Submodules,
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
            (Some(c), Submodules::Fetch { r#ref, local_ok }) => {
                mount_submodules(ev.trace(), root, c, r#ref, local_ok, lfs).map(Some)
            }
            (Some(c), Submodules::Local) => {
                let top = git::common_dir(root).and_then(|d| sys::fs::canonicalize(&d).ok());
                let top = top
                    .ok_or_else(|| format!("iets: '{}' is not a Git repository", root.display()))?;
                let repos = [root.to_path_buf()];
                mount_local_submodules(ev.trace(), root, &top, &repos, b"", c, lfs).map(Some)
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
            (
                "submodules".into(),
                AttrVal::Bool(!matches!(submodules, Submodules::Skip)),
            ),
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

/// Puts each submodule of `commit`, a revision of `repos[0]`, at its path
/// from the Git directories below `top`, never fetched. The other `repos`
/// are later places of the same repository: a linked worktree's own comes
/// before the main checkout's, which may have initialized more. `prefix`
/// places the tree in `root`, which messages name; `lfs` smudges.
fn mount_local_submodules(
    trace: &Trace,
    root: &Path,
    top: &Path,
    repos: &[PathBuf],
    prefix: &[u8],
    mut commit: Commit,
    lfs: bool,
) -> Result<Commit, String> {
    let git = scm::named("git").expect("iets knows git");
    for sub in git::submodules_at(&repos[0], &commit.rev)? {
        let path = [prefix, &sub.path].concat();
        let shown = String::from_utf8_lossy(&path).into_owned();
        // submodule.c:check_submodule_name, so that the name stays in `modules/`
        if sub.name.split(['/', '\\']).any(|c| c == "..") {
            return Err(format!(
                "iets: the name '{}' of the submodule '{shown}' leads out of its Git directory",
                sub.name
            ));
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in repos.iter().flat_map(|r| git::module_dirs(r, &sub.name)) {
            let Ok(dir) = sys::fs::canonicalize(&dir) else {
                continue;
            };
            if dir.starts_with(top) && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        // a copy that has the commit but not all its objects gives way to a
        // later one; its error counts only when no copy is whole
        let mut found = None;
        let mut unreadable = None;
        for (i, dir) in dirs.iter().enumerate() {
            match git.tree_at(&Trace::default(), dir, &sub.rev, false) {
                Ok(Some(c)) => {
                    found = Some((i, c));
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    unreadable.get_or_insert(e);
                }
            }
        }
        if let (None, Some(e)) = (&found, unreadable) {
            return Err(format!("iets: the submodule '{shown}': {e}"));
        }
        let Some((i, mut got)) = found else {
            return Err(format!(
                "iets: revision {} of the submodule '{shown}' is not in the Git directory of '{}', \
                 and iets fetches no submodule of a root flake; run `git submodule update --init \
                 --recursive` there",
                sub.rev,
                root.display()
            ));
        };
        // the one that has the commit first, then the others, in order
        dirs[..=i].rotate_right(1);
        if lfs {
            fetch::lfs::smudge(trace, &dirs[0], &sub.rev, &mut got.entries)?;
        }
        let prefix = [&path[..], b"/"].concat();
        let got = mount_local_submodules(trace, root, top, &dirs, &prefix, got, lfs)?;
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

/// [`commit_tree`] for a flake root, with its `subdir`, and with each
/// submodule read from the repository when `submodules` is set. The
/// revision has to be there: a root flake is never fetched.
#[allow(clippy::too_many_arguments)]
pub fn commit_source(
    ev: &mut Evaluator,
    scm: &'static dyn Scm,
    root: &Path,
    rev: &str,
    subdir: &str,
    shallow: bool,
    submodules: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let subs = match submodules {
        true => Submodules::Local,
        false => Submodules::Skip,
    };
    let Some(mut tree) = commit_tree(ev, scm, root, rev, "source", false, subs, false, pos)? else {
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
    let io = |e: String| Error::boxed(ErrorKind::Io, e, pos);
    let mut at = scm.snapshot(ev.trace(), root).map_err(io)?;
    if submodules {
        let within = ev.confined().then_some(root);
        add_submodules(ev.trace(), scm, root, &mut at, within).map_err(io)?;
    }
    let mut accepted = accepted_set(root, &at.files);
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
        SourceOrigin::tree(SrcPath::fs(root, Some(Arc::new(accepted))), hash, nar_size),
    );
    let mut attrs = Attrs::new();
    attrs.insert("type".into(), AttrVal::Str(scm.name().into()));
    attrs.insert(
        "url".into(),
        AttrVal::Str(format!(
            "file://{}",
            String::from_utf8_lossy(&sys::path_to_internal(root))
        )),
    );
    attrs.insert("narHash".into(), AttrVal::Str(hash.to_sri()));
    attrs.insert("lastModified".into(), AttrVal::Int(at.last_modified));
    // fetchTree.cc:emitTreeAttrs: a dirty tree shows no count
    let counts = at.countable && !at.dirty && at.rev.is_some();
    match at.rev {
        Some(h) if at.dirty => {
            attrs.insert(
                "dirtyShortRev".into(),
                AttrVal::Str(format!("{}-dirty", &h[..h.len().min(7)])),
            );
            attrs.insert("dirtyRev".into(), AttrVal::Str(h + "-dirty"));
        }
        Some(h) => {
            attrs.insert("rev".into(), AttrVal::Str(h));
        }
        None => {}
    }
    let tree = Tree {
        path,
        attrs,
        subdir: String::new(),
        counter: counts.then(|| (scm, root.to_path_buf())),
    };
    Ok((tree, at.dirty))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, SystemTime};

    #[cfg(unix)]
    use crate::git::tests::{commit, run};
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

    /// A submodule of a revision comes from `modules/` of the Git directory:
    /// a name that leads out of it and a commit that is not there fail, and
    /// name the submodule.
    #[cfg(unix)]
    #[rstest]
    #[case::found("sub", true, "")]
    #[case::not_fetched(
        "sub",
        false,
        "revision 1111111111111111111111111111111111111111 of the submodule 'sub'"
    )]
    #[case::name_leaves_modules("../../x", true, "leads out of its Git directory")]
    fn a_submodule_of_a_revision_is_read_from_the_git_directory(
        #[case] name: &str,
        #[case] there: bool,
        #[case] error: &str,
    ) {
        let d = tempfile::tempdir().unwrap();
        let (top, module) = (d.path().join("top"), d.path().join("module"));
        fs::create_dir_all(&top).unwrap();
        fs::create_dir_all(&module).unwrap();
        let mut sub = commit(&module, &[("data", "in the submodule")]);
        let gitmodules = format!("[submodule \"{name}\"]\npath = sub\nurl = ./nowhere\n");
        commit(&top, &[(".gitmodules", &gitmodules)]);
        if there {
            let modules = top.join(".git/modules");
            fs::create_dir_all(&modules).unwrap();
            fs::rename(module.join(".git"), modules.join(name)).unwrap();
        } else {
            sub = "1".repeat(40);
        }
        run(
            &top,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sub},sub"),
            ],
        );
        run(&top, &["commit", "-qm", "two"]);
        let rev = run(&top, &["rev-parse", "HEAD"]);
        let git = scm::named("git").unwrap();
        let at = git
            .tree_at(&Trace::default(), &top, &rev, false)
            .unwrap()
            .unwrap();
        let within = sys::fs::canonicalize(&top.join(".git")).unwrap();
        let repos = [top.clone()];
        match mount_local_submodules(&Trace::default(), &top, &within, &repos, b"", at, false) {
            Ok(c) => {
                assert!(error.is_empty(), "no error, want {error}");
                let data = c.entries.iter().find(|(p, _)| p == b"sub/data");
                assert!(
                    matches!(data, Some((_, Entry::File { bytes, .. })) if bytes == b"in the submodule")
                );
            }
            Err(e) => assert!(!error.is_empty() && e.contains(error), "{e}"),
        }
    }

    #[test]
    fn accepted_set_adds_parent_directories() {
        let root = PathBuf::from("/r");
        let files: HashSet<PathBuf> = ["/r/a/b/c.nix", "/r/d.nix"].map(PathBuf::from).into();
        let acc = accepted_set(&root, &files);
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
