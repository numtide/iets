//! `builtins.fetchGit` (fetchTree.cc with `isFetchGit`, git.cc). A local
//! working tree without a `ref` or a `rev` is copied the way the flake's own
//! tree is (git.cc:getAccessorFromWorkdir), so the tracing cache follows its
//! files. Any other fetch reads a commit (git.cc:getAccessorFromCommit), of
//! a local repository where it is, else of a clone (`crate::fetch::git`).

use crate::sys::{self, OsStrExt};
use std::path::{Path, PathBuf};

use super::fetch::{emit_tree_attrs, input_attrs};
use super::store_hooks;
use crate::error;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::fetch;
use crate::flake::{eval_error, flakeref};
use crate::lint::purity;
use crate::log;
use crate::runtime::Word;
use crate::source::{self, AttrVal, Attrs, Tree, bool_attr, scm, str_attr};

const NULL_REV: &str = "0000000000000000000000000000000000000000";

/// git.cc:GitInputScheme::allowedAttrs.
const ALLOWED: &[&str] = &[
    "url",
    "ref",
    "rev",
    "shallow",
    "submodules",
    "lfs",
    "exportIgnore",
    "lastModified",
    "revCount",
    "narHash",
    "allRefs",
    "name",
    "dirtyRev",
    "dirtyShortRev",
    "verifyCommit",
    "keytype",
    "publicKey",
    "publicKeys",
];

const FLAGS: &[&str] = &[
    "shallow",
    "submodules",
    "lfs",
    "exportIgnore",
    "allRefs",
    "verifyCommit",
];

pub fn fetch_git(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    ev.demand_during_dump()?;
    purity::unhashed_fetch(ev, "fetchGit", args[0], pos)?;
    let mut args = call_attrs(ev, args[0], pos)?;
    let Some(url) = str_attr(&args, "url").map(String::from) else {
        bail!(ErrorKind::Eval, pos, "input attribute 'url' is missing");
    };
    let fixed = match flakeref::fix_git_url(&url) {
        Ok(u) => u,
        Err(e @ error::Error::Unsupported(_)) if ev.pure() => return Err(eval_error(e, pos)),
        // git reads an SCP-like URL itself
        Err(error::Error::Unsupported(_)) => url.clone(),
        Err(e) => return Err(eval_error(e, pos)),
    };
    let submodules = bool_attr(&args, "submodules").unwrap_or(false);
    if !submodules {
        args.entry("exportIgnore".into())
            .or_insert(AttrVal::Bool(true));
    }
    if ev.pure() {
        check_locked(&args, &fixed, pos)?;
    }
    let shown = input_uri(&args, &fixed);
    source::check_uri(ev, &shown, pos)?;
    let lazy = !args.contains_key("narHash");
    let mut tree = tree_inner(ev, &args, &fixed, &shown, lazy, pos)?;
    // fetchTree.cc:emitTreeAttrs with `emptyRevFallback`
    tree.attrs
        .entry("rev".into())
        .or_insert_with(|| AttrVal::Str(NULL_REV.into()));
    if tree.counter.is_none() {
        tree.attrs
            .entry("revCount".into())
            .or_insert(AttrVal::Int(0));
    }
    check_nar_hash(&args, &tree, &shown, pos)?;
    emit_tree_attrs(ev, &tree, None, pos)
}

/// A `git` input that `fetchTree` got without a `narHash`. The set form of
/// `fetchTree` fetches `shallow` unless told otherwise (fetchTree.cc).
pub fn unhashed(ev: &mut Evaluator, mut args: Attrs, shallow: bool, pos: Pos) -> EvalResult<Tree> {
    let Some(url) = str_attr(&args, "url").map(String::from) else {
        bail!(ErrorKind::Eval, pos, "input attribute 'url' is missing");
    };
    let fixed = flakeref::fix_git_url(&url).map_err(|e| eval_error(e, pos))?;
    args.remove("type");
    check_attrs(&args, pos)?;
    if shallow {
        args.entry("shallow".into()).or_insert(AttrVal::Bool(true));
    }
    let shown = input_uri(&args, &fixed);
    let lazy = !args.contains_key("narHash");
    tree_inner(ev, &args, &fixed, &shown, lazy, pos)
}

/// git.cc:getAccessor reads an unpinned local checkout from the working tree.
pub(crate) fn tree(
    ev: &mut Evaluator,
    args: &Attrs,
    url: &str,
    shown: &str,
    pos: Pos,
) -> EvalResult<Tree> {
    tree_inner(ev, args, url, shown, false, pos)
}

fn tree_inner(
    ev: &mut Evaluator,
    args: &Attrs,
    url: &str,
    shown: &str,
    lazy: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let root = local_repository(ev, args, url, pos)?;
    if bool_attr(args, "submodules") == Some(true) && bool_attr(args, "exportIgnore") == Some(true)
    {
        bail!(
            ErrorKind::Unsupported,
            pos,
            "exportIgnore and submodules are not supported together yet"
        );
    }
    let unpinned = !args.contains_key("rev") && !args.contains_key("ref");
    let workdir = root.as_deref().filter(|r| r.join(".git").exists());
    match workdir {
        Some(root) if unpinned => {
            let tree = from_workdir(ev, args, root, lazy, pos)?;
            let rev = str_attr(&tree.attrs, "rev").filter(|r| *r != NULL_REV);
            verify(args, rev.map(|r| (root, r)), shown, pos)?;
            Ok(tree)
        }
        _ => from_commit_inner(ev, args, url, workdir, lazy, pos),
    }
}

/// Whether git may open the repository that `url` names, wherever on this
/// machine it is.
fn reads_any(ev: &Evaluator, args: &Attrs, url: &str) -> bool {
    if !ev.confined() {
        return true;
    }
    let fixed = flakeref::fix_git_url(url);
    let uri = input_uri(args, fixed.as_deref().unwrap_or(url));
    source::allowed_uris_permits(ev, &uri)
}

/// The directory of the repository that `url` names, when it is on this
/// machine and this evaluation may open it.
pub(crate) fn local_repository(
    ev: &Evaluator,
    args: &Attrs,
    url: &str,
    pos: Pos,
) -> EvalResult<Option<PathBuf>> {
    let Some(path) = local_git_path(url) else {
        return Ok(None);
    };
    if reads_any(ev, args, url) {
        let absolute = path.starts_with('/');
        return Ok(absolute.then(|| sys::path_from_internal(path.as_bytes())));
    }
    store_hooks::own_repository(ev, path.as_bytes(), pos).map(Some)
}

/// git.cc:getPublicKeys. `publicKeys` is the JSON of a list of keys, and
/// `publicKey` adds one more. OpenSSH reads each key's type from the key.
fn public_keys(args: &Attrs, pos: Pos) -> EvalResult<Vec<String>> {
    let mut keys = Vec::new();
    if let Some(json) = str_attr(args, "publicKeys") {
        let bad =
            |e: String| Error::boxed(ErrorKind::Eval, format!("invalid 'publicKeys': {e}"), pos);
        let list: Vec<serde_json::Value> =
            serde_json::from_str(json).map_err(|e| bad(e.to_string()))?;
        for k in list {
            let key = k.get("key").and_then(|v| v.as_str());
            keys.push(
                key.ok_or_else(|| bad("a key has no 'key'".into()))?
                    .to_string(),
            );
        }
    }
    keys.extend(str_attr(args, "publicKey").map(String::from));
    Ok(keys)
}

/// git.cc:verifyCommit. A `verifyCommit`, or any key, requires `rev` to be
/// signed by one of the keys. A dirty working tree has no commit to check.
fn verify(args: &Attrs, repo: Option<(&Path, &str)>, shown: &str, pos: Pos) -> EvalResult<()> {
    let keys = public_keys(args, pos)?;
    if !bool_attr(args, "verifyCommit").unwrap_or(!keys.is_empty()) {
        return Ok(());
    }
    let Some((repo, rev)) = repo else {
        bail!(
            ErrorKind::Eval,
            pos,
            "commit verification is required for Git repository '{shown}', but it's dirty"
        );
    };
    fetch::git::verify_commit(repo, rev, &keys).map_err(|e| Error::boxed(ErrorKind::Eval, e, pos))
}

/// fetchers.cc:Input::checkLocks for a `narHash` the call gives.
fn check_nar_hash(args: &Attrs, tree: &Tree, shown: &str, pos: Pos) -> EvalResult<()> {
    let (Some(want), Some(got)) = (str_attr(args, "narHash"), str_attr(&tree.attrs, "narHash"))
    else {
        return Ok(());
    };
    let want = source::parse_nar_hash(want)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    if want.to_sri() != got {
        bail!(
            ErrorKind::HashMismatch,
            pos,
            "NAR hash mismatch in input '{shown}', expected '{}' but got '{got}'",
            want.to_sri()
        );
    }
    Ok(())
}

/// fetchTree.cc:fetchTree with `isFetchGit`: a string is the URL, and an
/// attribute set has no `type`.
fn call_attrs(ev: &mut Evaluator, arg: Word, pos: Pos) -> EvalResult<Attrs> {
    let w = ev.force(arg)?;
    let Some(a) = w.as_attrs() else {
        let mut ctx = Vec::new();
        let what = "while evaluating the first argument passed to 'fetchGit'";
        let url = ev.coerce_to_string(w, &mut ctx, pos, what, false, false, true)?;
        let url = String::from_utf8_lossy(&url).into_owned();
        return Ok(Attrs::from([("url".into(), AttrVal::Str(url))]));
    };
    if a.get(ev.sym(b"type")).is_some() {
        bail!(ErrorKind::Eval, pos, "unexpected argument 'type'");
    }
    let attrs = input_attrs(ev, a, "fetchGit", pos)?;
    check_attrs(&attrs, pos)?;
    Ok(attrs)
}

/// fetchers.cc:Input::fromAttrs, then git.cc:inputFromAttrs.
fn check_attrs(attrs: &Attrs, pos: Pos) -> EvalResult<()> {
    if let Some(k) = attrs.keys().find(|k| !ALLOWED.contains(&k.as_str())) {
        bail!(
            ErrorKind::Eval,
            pos,
            "input attribute '{k}' not supported by scheme 'git'"
        );
    }
    if let Some(k) = FLAGS.iter().find(|k| {
        attrs
            .get(**k)
            .is_some_and(|v| !matches!(v, AttrVal::Bool(_)))
    }) {
        bail!(
            ErrorKind::Eval,
            pos,
            "input attribute '{k}' is not a Boolean"
        );
    }
    // a key of another type would turn verification off without a word
    if attrs
        .get("publicKey")
        .is_some_and(|v| !matches!(v, AttrVal::Str(_)))
    {
        bail!(
            ErrorKind::Eval,
            pos,
            "input attribute 'publicKey' is not a string"
        );
    }
    Ok(())
}

/// fetchers.cc:Input::to_string of the input `args` make.
fn input_string(args: &Attrs, url: &str) -> Option<String> {
    let mut input = args.clone();
    input.insert("type".into(), AttrVal::Str("git".into()));
    input.insert("url".into(), AttrVal::Str(url.into()));
    flakeref::attrs_to_string(input).ok()
}

/// The input `args` make, as Nix prints it and compares it with `allowed-uris`.
fn input_uri(args: &Attrs, url: &str) -> String {
    input_string(args, url).unwrap_or_else(|| url.into())
}

/// fetchTree.cc:fetchTree: a pure evaluation fetches a `rev` that is not
/// the null revision, or warns and fetches what a `narHash` checks.
fn check_locked(args: &Attrs, url: &str, pos: Pos) -> EvalResult<()> {
    if str_attr(args, "rev").is_some_and(|r| r != NULL_REV) {
        return Ok(());
    }
    let shown = match input_string(args, url) {
        Some(s) => s,
        None => bail!(
            ErrorKind::Unsupported,
            pos,
            "an unlocked Git input '{url}' in pure evaluation mode is not supported"
        ),
    };
    if args.contains_key("narHash") {
        log::line(&format!(
            "warning: Input '{shown}' is unlocked (e.g. lacks a Git revision) but is checked by NAR hash. \
             This is not reproducible and will break after garbage collection or when shared."
        ));
        return Ok(());
    }
    bail!(
        ErrorKind::Eval,
        pos,
        "in pure evaluation mode, 'fetchGit' doesn't fetch unlocked input '{shown}'"
    )
}

/// git.cc:getRepoInfo: the local path of a Git input, if it has one.
pub(crate) fn local_git_path(url: &str) -> Option<String> {
    let url = url.strip_prefix("git+").unwrap_or(url);
    if url.starts_with('/') {
        Some(url.to_string())
    } else {
        flakeref::file_url_path(url)
    }
}

/// git.cc:getAccessorFromWorkdir, with fetchTree.cc:emitTreeAttrs'
/// `emptyRevFallback`.
fn from_workdir(
    ev: &mut Evaluator,
    args: &Attrs,
    root: &Path,
    lazy: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let git = scm::named("git").expect("iets knows git");
    let marker = git.root_marker(root);
    ev.trace().stat_now(marker.as_os_str().as_bytes(), true);
    let submodules = bool_attr(args, "submodules").unwrap_or(false);
    let export = bool_attr(args, "exportIgnore").unwrap_or(false);
    let name = str_attr(args, "name").unwrap_or("source");
    let (mut tree, dirty) = if lazy {
        source::lazy_workdir(ev, git, root, name, export, submodules, pos)?
    } else {
        source::workdir(ev, git, root, name, export, submodules, pos)?
    };
    let shallow = bool_attr(args, "shallow").unwrap_or(false);
    // a shallow clone has no count, which Nix reports when it is read
    if !dirty && !shallow && tree.counter.is_none() {
        tree.counter = Some((git, root.to_path_buf()));
    }
    if dirty {
        log::evaluation_message(&format!("warning: Git tree '{}' is dirty", root.display()));
    }
    if shallow {
        tree.counter = None;
    }
    let a = &mut tree.attrs;
    a.insert("submodules".into(), AttrVal::Bool(submodules));
    // a clean repository without a commit
    if !dirty {
        a.entry("rev".into())
            .or_insert_with(|| AttrVal::Str(NULL_REV.into()));
    }
    Ok(tree)
}

/// git.cc:getAccessorFromCommit: the tree of `rev`, or of the commit `ref`
/// names, else of the default branch. A local working tree is read where it
/// is, its refs observed. Any other repository is fetched into its clone
/// (`fetch::git`), and without a `rev` the run cannot be cached.
pub(crate) fn from_commit(
    ev: &mut Evaluator,
    args: &Attrs,
    url: &str,
    workdir: Option<&Path>,
    pos: Pos,
) -> EvalResult<Tree> {
    from_commit_inner(ev, args, url, workdir, false, pos)
}

fn from_commit_inner(
    ev: &mut Evaluator,
    args: &Attrs,
    url: &str,
    workdir: Option<&Path>,
    lazy: bool,
    pos: Pos,
) -> EvalResult<Tree> {
    let git = scm::named("git").expect("iets knows git");
    let io = |e: String| Error::boxed(ErrorKind::Io, e, pos);
    let rev = str_attr(args, "rev");
    let r#ref = str_attr(args, "ref");
    if let Some(r) = rev.filter(|r| !is_rev(r)) {
        bail!(ErrorKind::Eval, pos, "invalid Git revision '{r}'");
    }
    if let Some(r) = r#ref.filter(|r| !is_ref_name(r)) {
        bail!(ErrorKind::Eval, pos, "invalid Git branch/tag name '{r}'");
    }
    let (repo, rev, r#ref) = match workdir {
        Some(root) => {
            let r#ref = r#ref.unwrap_or("HEAD");
            let rev = match rev {
                Some(rev) => rev.to_string(),
                None => git
                    .resolve(ev.trace(), root, r#ref)
                    .map_err(io)?
                    .ok_or_else(|| {
                        io(format!(
                            "resolving Git reference '{ref}' in '{}'",
                            root.display()
                        ))
                    })?,
            };
            (root.to_path_buf(), rev, r#ref.to_string())
        }
        None => {
            if rev.is_none() {
                ev.trace().mark_uncacheable();
            }
            let want = fetch::git::Want {
                url,
                rev,
                r#ref,
                all_refs: bool_attr(args, "allRefs").unwrap_or(false),
                local_ok: match fetch::git::is_remote(url) {
                    // the `insteadOf` of the user can name a mirror that is
                    // on this machine, and a `..` leads out of it
                    true => !ev.confined() || !source::climbs(url),
                    false => reads_any(ev, args, url),
                },
            };
            let got = fetch::git::open(&want).map_err(io)?;
            (got.repo, got.rev, got.r#ref)
        }
    };
    verify(args, Some((&repo, &rev)), url, pos)?;
    let export = bool_attr(args, "exportIgnore").unwrap_or(false);
    let submodules = bool_attr(args, "submodules").unwrap_or(false);
    let name = str_attr(args, "name").unwrap_or("source");
    let r = submodules.then_some(r#ref.as_str());
    // a confined evaluation opens a local repository only where
    // `local_repository` allows, which a submodule's URL would get around
    let local_ok = fetch::git::is_local(url) && !ev.confined();
    let lfs = bool_attr(args, "lfs").unwrap_or(false);
    let shallow = bool_attr(args, "shallow").unwrap_or(false);
    // `Src::GitTree` reads raw commit objects without `.gitattributes`
    // export-ignore, submodule expansion, or LFS smudging, so stay eager when
    // any of those applies.
    let tree = if lazy && workdir.is_some() && !export && !submodules && !lfs {
        source::lazy_commit_tree(ev, git, &repo, &rev, name, shallow, pos)?
    } else {
        source::commit_tree(ev, git, &repo, &rev, name, export, r, local_ok, lfs, pos)?
    };
    let Some(mut tree) = tree else {
        bail!(
            ErrorKind::Io,
            pos,
            "Cannot find Git revision '{rev}' in ref '{ref}' of repository '{url}'!"
        );
    };
    tree.attrs.insert("url".into(), AttrVal::Str(url.into()));
    if shallow {
        tree.counter = None;
    }
    for k in ["lastModified", "revCount"] {
        if let Some(v) = args.get(k) {
            tree.attrs.insert(k.into(), v.clone());
            tree.counter = tree.counter.filter(|_| k != "revCount");
        }
    }
    Ok(tree)
}

/// A full revision that is not the null one.
fn is_rev(r: &str) -> bool {
    r.len() == 40 && r != NULL_REV && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A branch or tag name by the rules of `git check-ref-format`. It cannot
/// start with `-`, so git never reads it as an option.
fn is_ref_name(r: &str) -> bool {
    let bad = |b: u8| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b);
    !r.is_empty()
        && r != "@"
        && !r.starts_with('-')
        && !r.ends_with('.')
        && !r.contains("..")
        && !r.contains("@{")
        && !r.bytes().any(bad)
        && r.split('/')
            .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn only_a_full_lowercase_rev_is_a_rev() {
        let rev = "61c2d57b4c40383bc42bf989900543aaba01d24f";
        assert!(is_rev(rev));
        assert!(!is_rev(NULL_REV));
        assert!(!is_rev(&rev.to_uppercase()));
        assert!(!is_rev(&rev[..7]));
    }

    #[rstest]
    fn a_plain_ref_name_is_read_by_iets(
        #[values(
            "main",
            "HEAD",
            "v1.0",
            "refs/tags/v1",
            "a_b+c",
            "release@2026",
            "a=b",
            "a@b{c}"
        )]
        r: &str,
    ) {
        assert!(is_ref_name(r));
    }

    #[rstest]
    fn a_ref_name_git_would_refuse_is_not(
        #[values(
            "", "-x", "/a", "a/", "a..b", "a//b", "a b", "a~1", "a^", "x.", ".x", "a/.b", "@",
            "a@{1}", "a.lock", "a.lock/b", "a:b", "a?", "a*", "a[", "a\\b", "a\tb"
        )]
        r: &str,
    ) {
        assert!(!is_ref_name(r));
    }

    #[rstest]
    #[case("/r/a b", Some("/r/a b"))]
    #[case("file:///r/x", Some("/r/x"))]
    #[case("git+file:///r/x", Some("/r/x"))]
    #[case("rel/x", Some("rel/x"))]
    #[case("https://x.org/a.git", None)]
    fn a_local_git_url_names_its_path(#[case] url: &str, #[case] root: Option<&str>) {
        let fixed = flakeref::fix_git_url(url).unwrap();
        assert_eq!(local_git_path(&fixed).as_deref(), root);
    }
}
