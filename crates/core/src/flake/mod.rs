//! Locked flakes: `PATH#attr.path` on the command line and
//! `builtins.getFlake`, evaluated through
//! Nix 2.36.0's `call-flake.nix` (with a virtual import path and separate
//! `outputs` handle for lazy roots) with `fetchTree` for
//! the locked inputs and the root tree copied like Nix copies it. Only a
//! complete `flake.lock` is accepted, or none for a flake without inputs;
//! nothing is locked or looked up in a registry. See
//! docs/reference/flakes.md.

pub mod flakeref;

use std::path::{Component, Path, PathBuf};
use std::{io, mem};

use crate::builtins::fetch::{self, fetch_tree};
use crate::builtins::fetch_git;
use crate::builtins::store_hooks::{self, locate};
use crate::compile;
use crate::compile::ir::ParamIr;
use crate::error::{Error, Result};
use crate::eval::{Error as EvalError, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::ignored;
use crate::runtime::{AttrsObj, Value, Word};
use crate::source::lock::Declared;
use crate::source::{self, AttrVal, SourceRef, lock};
use crate::trace::Kind;
use crate::{argv, sys, treestore};

pub const CALL_FLAKE: &str = include_str!("call-flake.nix");
pub const LOCK_ERROR: &str = "flake.lock missing or incomplete, run nix flake lock";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeRef {
    /// The directory holding `flake.nix` and `flake.lock`.
    pub dir: PathBuf,
    /// Where its tree comes from (flakeref.cc: a directory inside a
    /// working tree is `git+file://`, everything else is `path:`).
    pub source: SourceRef,
    /// The attribute path after `#`, selected from the flake's outputs.
    pub attr: Vec<String>,
    /// `source` came from a probe for a working tree, not from an explicit
    /// `path:`, so the evaluation records what the probe saw.
    pub probed: bool,
    /// `--reference-lock-file PATH`, read in place of `dir/flake.lock`.
    pub lock: Option<PathBuf>,
}

/// A command-line input that names a flake rather than a `.nix` file: it
/// has a `#`, a `path:` prefix, the `file:` URL of a checkout an SCM names
/// (`git+file:`), or is a directory with `flake.nix` and no `default.nix`.
pub fn is_flake_ref(arg: &str) -> bool {
    if arg.contains('#') || arg.starts_with("path:") {
        return true;
    }
    if let Some((scm, _)) = arg.split_once("+file:")
        && source::scm::named(scm).is_some()
    {
        return true;
    }
    let p = Path::new(arg);
    p.join("flake.nix").is_file() && !p.join("default.nix").exists()
}

/// flakeref.cc:parseFlakeIdRef: `ID[/REF-OR-REV]`, with ID
/// `[a-zA-Z][a-zA-Z0-9_-]*`, is a registry lookup even where a directory of
/// that name exists; a path needs `./`.
fn is_indirect(loc: &str) -> bool {
    let loc = loc.strip_prefix("flake:").unwrap_or(loc);
    let (id, rest) = loc
        .split_once('/')
        .map_or((loc, None), |(i, r)| (i, Some(r)));
    let mut id = id.chars();
    id.next().is_some_and(|c| c.is_ascii_alphabetic())
        && id.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && rest.is_none_or(|r| {
            r.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '@')
                && r.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_./@+-".contains(c))
        })
}

/// `PATH[#attr.path]`, parsed by `flakeref::parse` with cwd as the base
/// directory. Only a local path is taken: `.`, `./x`, `/abs`, `~/x` or
/// `path:…`.
pub fn parse_flake_ref(arg: &str, cwd: &[u8], home: Option<&[u8]>) -> Result<FlakeRef> {
    // `C:\x#a` is a path on Windows, and `flakeref` would read `C` as a scheme
    let (head, fragment) = arg
        .split_once('#')
        .map_or((arg, None), |(h, f)| (h, Some(f)));
    let native = String::from_utf8_lossy(&sys::from_native(head.as_bytes())).into_owned();
    let arg = &match fragment {
        Some(f) => format!("{native}#{f}"),
        None => native,
    };
    let p = flakeref::parse(arg)?;
    let loc = arg.split('#').next().unwrap_or(arg);
    let ty = source::str_attr(&p.input, "type");
    // A checkout an SCM names: CI pins the tree it evaluates as
    // `git+file:///path?ref=HEAD&rev=SHA`, which this process reads out of
    // the repository beside it (docs/reference/flakes.md).
    if let Some(scm) = ty.filter(|_| !p.bare).and_then(source::scm::named) {
        let root = scm_root(&p, scm, loc)?;
        return scm_flake(&p, scm, loc, parse_attr_path(&p.fragment)?, root);
    }
    let why = match ty {
        Some("path") => None,
        Some("indirect") => Some(format!(
            "flake registry references ({loc}#…) are not supported; use a path or a locked input"
        )),
        ty => Some(format!(
            "flake reference '{loc}' is a '{}' input; only local paths are supported (iets cannot fetch a root flake)",
            ty.unwrap_or("")
        )),
    };
    if let Some(why) = why {
        return Err(Error::Unsupported(why));
    }
    let submodules =
        p.bare && p.input.len() == 3 && source::str_attr(&p.input, "submodules") == Some("1");
    if (p.input.len() > 2 && !submodules) || !p.dir.is_empty() {
        return Err(Error::Unsupported(format!(
            "query parameters in flake reference '{arg}' are not supported"
        )));
    }
    let loc = source::str_attr(&p.input, "path").unwrap_or("");
    let full = match loc.strip_prefix('~') {
        Some(rest) if p.bare && (rest.is_empty() || rest.starts_with('/')) => {
            let Some(h) = home else {
                return Err(Error::Flake("iets: $HOME is not set".to_string()));
            };
            [h, rest.as_bytes()].concat()
        }
        _ if loc.starts_with('/') => loc.as_bytes().to_vec(),
        _ => [cwd, b"/", loc.as_bytes()].concat(),
    };
    let mut fr = local_flake(&full, !p.bare, parse_attr_path(&p.fragment)?)?;
    if submodules {
        fr.source = match &fr.source {
            SourceRef::Tracked { scm, root, subdir } if scm.name() == "git" => {
                SourceRef::Submodules {
                    root: root.clone(),
                    subdir: subdir.clone(),
                }
            }
            _ => {
                return Err(Error::Unsupported(
                    "'submodules=1' needs a local Git checkout".into(),
                ));
            }
        };
    }
    Ok(fr)
}

/// The local repository path named by an explicit SCM URL.
fn scm_root(p: &flakeref::Parsed, scm: &dyn source::scm::Scm, loc: &str) -> Result<PathBuf> {
    let url = source::str_attr(&p.input, "url").unwrap_or("");
    let Some(root) = flakeref::file_url_path(url).filter(|r| r.starts_with('/')) else {
        return Err(Error::Unsupported(format!(
            "flake reference '{loc}' is a '{}' input; only local paths are supported (iets cannot fetch a root flake)",
            scm.name()
        )));
    };
    Ok(sys::path_from_internal(root.as_bytes()))
}

/// `git+file:///path[?ref=…&rev=…][&shallow=1][&dir=…]`: the flake in `dir`
/// of that tree. With a `rev` the source is that revision, read out of the
/// repository; without one it is the working tree, as Nix reads it. A `ref`
/// beside a `rev` is advisory, as it is for Nix: the rev names the tree.
/// `shallow=1` drops `revCount`, so a shallow clone works. The lock file
/// comes from the same tree as `flake.nix`.
fn scm_flake(
    p: &flakeref::Parsed,
    scm: &'static dyn source::scm::Scm,
    loc: &str,
    attr: Vec<String>,
    root: PathBuf,
) -> Result<FlakeRef> {
    const KNOWN: [&str; 5] = ["type", "url", "ref", "rev", "shallow"];
    if Path::new(&p.dir).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(Error::Unsupported(format!(
            "'dir' in flake reference '{loc}' must stay inside the source tree"
        )));
    }
    if let Some(k) = p.input.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(Error::Unsupported(format!(
            "'{k}' in flake reference '{loc}' is not supported"
        )));
    }
    let dir = root.join(&p.dir);
    let source = if let Some(rev) = source::str_attr(&p.input, "rev") {
        if !flakeref::is_rev(rev) {
            return Err(Error::Flake(format!(
                "flake reference '{loc}': 'rev={rev}' is not a revision; name the 40 hex digits of a commit"
            )));
        }
        SourceRef::Commit {
            scm,
            root,
            rev: rev.to_string(),
            r#ref: source::str_attr(&p.input, "ref").map(str::to_owned),
            subdir: p.dir.clone(),
            shallow: source::bool_attr(&p.input, "shallow").unwrap_or(false),
        }
    } else {
        if let Some(k) = ["ref", "shallow"]
            .into_iter()
            .find(|k| p.input.contains_key(*k))
        {
            return Err(Error::Unsupported(format!(
                "flake reference '{loc}' names a '{k}' but no 'rev'; iets resolves no reference of a root flake, so name the rev or the directory"
            )));
        }
        if !scm.root_marker(&root).exists() {
            return Err(Error::Unsupported(format!(
                "flake reference '{loc}' does not name a local {} working tree",
                scm.title()
            )));
        }
        SourceRef::Tracked {
            scm,
            root: sys::fs::canonicalize(&root).unwrap_or(root),
            subdir: p.dir.clone(),
        }
    };
    Ok(FlakeRef {
        dir,
        source,
        attr,
        probed: false,
        lock: None,
    })
}

/// The flake in directory `full`: a `path:` input, or unless `explicit_path`
/// the input of the working tree holding it (`git+file:`).
fn local_flake(full: &[u8], explicit_path: bool, attr: Vec<String>) -> Result<FlakeRef> {
    let full = compile::canon_path(full);
    let dir = sys::path_from_internal(&full);
    if !dir.is_dir() {
        return Err(Error::Flake(format!(
            "path '{}' is not a flake (because it's not a directory)",
            dir.display()
        )));
    }
    if !dir.join("flake.nix").is_file() {
        return Err(Error::Flake(format!(
            "path '{}' is not a flake (because it doesn't contain a 'flake.nix' file)",
            dir.display()
        )));
    }
    let source = if explicit_path {
        SourceRef::Path(dir.clone())
    } else {
        // git.cc opens the repository, which resolves the directory: a link to
        // a working tree is that tree, not a copy of the link object
        let real = sys::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        source::scm::detect(&real).map_or_else(
            || SourceRef::Path(dir.clone()),
            |(scm, root)| SourceRef::Tracked {
                scm,
                subdir: real
                    .strip_prefix(&root)
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                root,
            },
        )
    };
    Ok(FlakeRef {
        dir,
        source,
        attr,
        probed: !explicit_path,
        lock: None,
    })
}

/// attr-path.cc:parseAttrPath: `.` separates, `"..."` quotes.
pub fn parse_attr_path(s: &str) -> Result<Vec<String>> {
    let s = &*argv::text(s);
    let mut res = Vec::new();
    let mut cur = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match c {
            '.' => res.push(mem::take(&mut cur)),
            '"' => loop {
                match it.next() {
                    None => {
                        return Err(Error::Flake(format!(
                            "missing closing quote in selection path '{s}'"
                        )));
                    }
                    Some('"') => break,
                    Some(c) => cur.push(c),
                }
            },
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        res.push(cur);
    }
    Ok(res)
}

/// The unforced `result` and `outputs` handles returned by `call-flake.nix`.
/// Selecting from `outputs` avoids forcing `sourceInfo` unless the flake's
/// `outputs` function inspects `self`.
#[derive(Clone, Copy)]
pub struct LoadedFlake {
    pub result: Word,
    pub outputs: Word,
}

/// Evaluates the top-level flake into its unforced `result` and `outputs`.
pub fn eval_flake_loaded(ev: &mut Evaluator, fr: &FlakeRef) -> EvalResult<LoadedFlake> {
    load_flake(ev, fr, true)
}

/// `top`: the flake a command names, whose `nixConfig` Nix would apply;
/// `builtins.getFlake` loads one that is not.
fn load_flake(ev: &mut Evaluator, fr: &FlakeRef, top: bool) -> EvalResult<LoadedFlake> {
    let pos = Pos::NONE;
    if fr.probed {
        let found = match &fr.source {
            SourceRef::Tracked { root, .. } | SourceRef::Submodules { root, .. } => {
                Some(root.as_path())
            }
            _ => None,
        };
        source::scm::record_detect(ev.trace(), &fr.dir, found);
    }
    let root = source::lazy_tree(ev, &fr.source, pos)?;
    load_flake_tree(ev, fr, root, top, true)
}

fn load_flake_tree(
    ev: &mut Evaluator,
    fr: &FlakeRef,
    root: source::Tree,
    top: bool,
    apply_self: bool,
) -> EvalResult<LoadedFlake> {
    let pos = Pos::NONE;
    let store = root.path.to_full_string();
    let base = sys::from_native(store.as_bytes());
    let resolved;
    let (flake_dir, subdir) = if root.subdir.is_empty() {
        (base.as_ref(), b"".as_slice())
    } else {
        let dir = [base.as_ref(), b"/", root.subdir.as_bytes()].concat();
        // The tracked-file filter indexes the target directory's paths.
        resolved = store_hooks::resolve_links(ev, &dir, store_hooks::Follow::Full, pos)?;
        let Some(rest) = resolved
            .strip_prefix(base.as_ref())
            .filter(|rest| rest.is_empty() || rest[0] == b'/')
        else {
            return Err(EvalError::boxed(
                ErrorKind::Eval,
                format!(
                    "flake subdirectory '{}' escapes its source tree",
                    root.subdir
                ),
                pos,
            ));
        };
        (resolved.as_slice(), rest.strip_prefix(b"/").unwrap_or(rest))
    };
    let v = ev.eval_file(&[flake_dir, b"/flake.nix"].concat(), pos)?;
    let attrs = ev.force_attrs(v, pos, "while evaluating flake.nix")?;
    check_schema(ev, attrs)?;
    let inputs = match attrs.get(ev.sym(b"inputs")) {
        Some(a) => Some(ev.force_attrs(
            a.cell.get(),
            pos,
            "while evaluating the 'inputs' attribute of flake.nix",
        )?),
        None => None,
    };
    if apply_self
        && let Some(a) = inputs.and_then(|a| a.get(ev.sym(b"self")))
        && let Some(tree) = refetch_self(ev, fr, &root, a.cell.get(), pos)?
    {
        return load_flake_tree(ev, fr, tree, top, false);
    }
    let tree_lock = [flake_dir, b"/flake.lock"].concat();
    if fr.lock.is_none() && store_hooks::stat(ev, &tree_lock, false) == Kind::Symlink {
        return Err(EvalError::boxed(
            ErrorKind::Unsupported,
            format!(
                "lock file '{}' is a symlink",
                sys::path_from_internal(&tree_lock).display()
            ),
            pos,
        ));
    }
    let read_lock = match &fr.lock {
        Some(path) => ev.trace().read_file(path),
        None => store_hooks::resolve(ev, &tree_lock)
            .read(ev, false)
            .map_err(|(_, e)| e),
    };
    let lock_bytes = match read_lock {
        Ok(b) => b,
        // flake.cc locks a flake without inputs to an empty lock and writes
        // no file; one that declares inputs fails check_declared_inputs
        Err(e) if e.kind() == io::ErrorKind::NotFound && fr.lock.is_none() => {
            store_hooks::stat(ev, &tree_lock, true);
            lock::EMPTY.as_bytes().to_vec()
        }
        Err(_) => {
            let msg = match &fr.lock {
                Some(p) => format!("cannot read the lock file '{}'", p.display()),
                None => LOCK_ERROR.to_string(),
            };
            return Err(EvalError::boxed(ErrorKind::Unsupported, msg, pos));
        }
    };
    let lock = lock::check(&lock_bytes).map_err(|why| {
        let mut e = EvalError::boxed(ErrorKind::Unsupported, format!("{LOCK_ERROR} ({why})"), pos);
        e.hint = why.to_report().hint;
        e
    })?;
    for (hash, name) in lock.nar_hash_names() {
        ev.input_names.insert(hash.to_string(), name.to_string());
    }

    let is_lazy = ev.known.lazy(&root.path).is_some();
    let source_info = fetch::emit_lazy_tree_attrs(ev, &root, Some("self"), pos)?;
    ev.known.name_flake(&root.path, lock.root.clone());
    if top {
        ev.known.mark_root(&root.path, fr.source.local());
    }
    check_declared_inputs(ev, attrs, inputs, &lock, pos)?;
    if top && attrs.get(ev.sym(b"nixConfig")).is_some() {
        ignored::nix_config_seen();
    }

    let ir = ev.compile_internal(b"\xc2\xabcall-flake\xc2\xbb", CALL_FLAKE.as_bytes())?;
    let root_env = ev.root_env;
    let call_flake = ev.eval(root_env, ir)?;
    let lock_str = ev.mk_string(&lock_bytes);
    let dir_w = ev.mk_string(subdir);
    let mut ov = vec![
        (ev.sym(b"sourceInfo"), pos, source_info),
        (ev.sym(b"dir"), pos, dir_w),
    ];
    if is_lazy {
        let path_w = ev.mk_string(base.as_ref());
        ov.push((ev.sym(b"path"), pos, path_w));
    }
    let ov = ev.mk_attrs(&mut ov, pos)?;
    let mut overrides = vec![(ev.sym(lock.root.as_bytes()), pos, ov)];
    let overrides = ev.mk_attrs(&mut overrides, pos)?;
    // its own primop, not the one in `builtins`: in classic mode that
    // one is there only with `fetch-tree` or `flakes` (`builtins::exposed`),
    // and `call-flake.nix` needs it either way
    let fetch_sym = ev.sym(b"fetchTree");
    let fetch_tree = ev.arena.mk_primop("fetchTree", 1, fetch_tree, fetch_sym);
    let pair = ev.apply(call_flake, &[lock_str, overrides, fetch_tree], pos)?;
    let pair = ev.force_attrs(pair, pos, "while evaluating the flake")?;
    let result = pair
        .get(ev.sym(b"result"))
        .expect("call-flake.nix returns result")
        .cell
        .get();
    let outputs = pair
        .get(ev.sym(b"outputs"))
        .expect("call-flake.nix returns outputs")
        .cell
        .get();
    Ok(LoadedFlake { result, outputs })
}

/// flake-primops.cc:prim_getFlake on a local path, parsed by
/// `flakeref::parse_absolute`. Impure, or pure on a `path:` reference with a
/// `narHash` the tree matches or a local SCM reference locked by a revision.
/// Nothing is locked here. A directory is always a `path:` input, even
/// inside a git repository: flakeref.cc looks for `.git` only when it has a
/// base directory, and getFlake passes none. A virtual copy stands for its
/// local tree.
pub fn get_flake(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    ev.demand_during_dump()?;
    let s = ev.force_string_no_ctx(
        args[0],
        pos,
        "while evaluating the argument passed to builtins.getFlake",
    )?;
    let s = String::from_utf8_lossy(s).into_owned();
    let p = flakeref::parse_absolute(&s).map_err(|e| eval_error(e, pos))?;
    let unsupported = |why: &str| {
        let msg = format!("builtins.getFlake on '{s}' {why} is not supported");
        EvalError::boxed(ErrorKind::Unsupported, msg, pos)
    };
    // Nix fetches a flake without `checkURI`. iets checks, so that a
    // restricted evaluation contacts no host `allowed-uris` does not permit.
    // A `path` flake is checked as a path where it is read.
    if source::str_attr(&p.input, "type") != Some("path") {
        source::check_input_uri(ev, &p.input, pos)?;
    }
    if let Some(scm) = source::str_attr(&p.input, "type").and_then(source::scm::named) {
        if ev.pure() && !p.input.contains_key("rev") {
            return Err(unsupported(
                "without a locked revision in pure evaluation mode",
            ));
        }
        if scm.name() == "git" && git_is_fetched(&p.input) {
            let tree = fetch_git::unhashed(ev, p.input.clone(), false, pos)?;
            return fetched_flake(ev, p.input, tree, p.dir);
        }
        let named = scm_root(&p, scm, &s).map_err(|e| eval_error(e, pos))?;
        let url = source::str_attr(&p.input, "url").unwrap_or("");
        let root = fetch_git::local_repository(ev, &p.input, url, pos)
            // Nix can fetch a locked source outside the native allow list.
            // Classic mode must delegate that case rather than reject it.
            .map_err(|mut e| {
                e.kind = ErrorKind::Unsupported;
                e
            })?
            .unwrap_or(named);
        if !p.input.contains_key("rev") && ev.trace().is_on() {
            ev.trace()
                .stat_now(&sys::path_to_internal(&scm.root_marker(&root)), true);
        }
        let fr =
            scm_flake(&p, scm, &s, Vec::new(), root.clone()).map_err(|e| eval_error(e, pos))?;
        if let SourceRef::Tracked { root: real, .. } = &fr.source {
            ev.trace().canon(&sys::path_to_internal(&root), Some(real));
        }
        let loaded = load_flake(ev, &fr, false)?;
        return ev.force(loaded.result);
    }
    if matches!(
        source::str_attr(&p.input, "type"),
        Some("github" | "gitlab")
    ) {
        return forge_flake(ev, p, &s, pos);
    }
    if source::str_attr(&p.input, "type") == Some("tarball") {
        if ev.pure() && !p.input.contains_key("narHash") {
            // flake-primops.cc prints the primop's position, which it never has
            bail!(
                ErrorKind::Eval,
                pos,
                "cannot call 'getFlake' on unlocked flake reference '{s}', at «none»:0 (use --impure to override)"
            );
        }
        let source = SourceRef::Locked(p.input);
        let tree = source::tree(ev, &source, pos)?;
        let SourceRef::Locked(input) = source else {
            unreachable!()
        };
        return fetched_flake(ev, input, tree, p.dir);
    }
    const PATH_ATTRS: [&str; 6] = ["type", "path", "narHash", "lastModified", "rev", "revCount"];
    if !p.dir.is_empty() || p.input.keys().any(|k| !PATH_ATTRS.contains(&k.as_str())) {
        return Err(unsupported("(only a local path)"));
    }
    let expected = source::str_attr(&p.input, "narHash")
        .map(source::parse_nar_hash)
        .transpose()
        .map_err(|e| eval_error(e, pos))?;
    if expected.is_none() && ev.pure() {
        // a rev may lock it; the real nix decides that
        if p.input.contains_key("rev") || p.input.contains_key("narHash") {
            return Err(unsupported("in pure evaluation mode"));
        }
        // flake-primops.cc prints the primop's position, which it never has
        return Err(EvalError::boxed(
            ErrorKind::Eval,
            format!(
                "cannot call 'getFlake' on unlocked flake reference '{s}', at «none»:0 (use --impure to override)"
            ),
            pos,
        ));
    }
    let Some(path) = source::str_attr(&p.input, "path") else {
        return Err(unsupported("(only a local path)"));
    };
    if expected.is_none()
        && let Some(mut root) = fetch::lazy_local_path(ev, path, pos)?
    {
        let fr = local_flake(path.as_bytes(), true, Vec::new()).map_err(|e| eval_error(e, pos))?;
        for (k, v) in p.input {
            root.attrs.insert(k, v);
        }
        let loaded = load_flake_tree(ev, &fr, root, false, true)?;
        return ev.force(loaded.result);
    }
    let (hash, mtime) = match fetch::path_nar_hash(ev, path, expected.as_ref(), pos)? {
        Ok(found) => found,
        Err(got) => {
            let expected = expected.expect("only a narHash mismatches");
            let msg = format!(
                "NAR hash mismatch in input '{s}', expected '{}' but got '{}'",
                expected.to_sri(),
                got.to_sri()
            );
            return Err(EvalError::boxed(ErrorKind::Eval, msg, pos));
        }
    };
    let full = match locate(ev, path.as_bytes()) {
        Some(at) if !at.hidden() => match at.local() {
            Some(local) => sys::path_to_internal(&local),
            None => return Err(unsupported("(a fetched input)")),
        },
        _ => path.as_bytes().to_vec(),
    };
    let fr = local_flake(&full, true, Vec::new()).map_err(|e| eval_error(e, pos))?;
    let mut attrs = p.input;
    attrs.insert("narHash".into(), AttrVal::Str(hash.to_sri()));
    attrs
        .entry("lastModified".into())
        .or_insert(AttrVal::Int(mtime.max(0) as u64));
    let root = source::Tree {
        path: treestore::store_path("source", &hash).map_err(|e| eval_error(e, pos))?,
        attrs,
        subdir: String::new(),
        counter: None,
    };
    let loaded = load_flake_tree(ev, &fr, root, false, true)?;
    ev.force(loaded.result)
}

/// [`get_flake`] on a `github` or `gitlab` reference. Without a `rev`, the
/// forge says which commit the reference names, and that commit replaces the
/// `ref`, as in github.cc.
fn forge_flake(ev: &mut Evaluator, p: flakeref::Parsed, s: &str, pos: Pos) -> EvalResult<Word> {
    let mut attrs = p.input;
    if !attrs.contains_key("rev") {
        if ev.pure() {
            // flake-primops.cc prints the primop's position, which it never has
            bail!(
                ErrorKind::Eval,
                pos,
                "cannot call 'getFlake' on unlocked flake reference '{s}', at «none»:0 (use --impure to override)"
            );
        }
        let rev = source::resolve_ref(ev, &attrs, pos)?;
        attrs.remove("ref");
        attrs.insert("rev".into(), AttrVal::Str(rev));
    }
    // `get_flake` checked the reference before the branch became a commit.
    let root = source::locked_unchecked(ev, &attrs, pos)?;
    fetched_flake(ev, attrs, root, p.dir)
}

/// A `git` reference that [`get_flake`] gets from the fetcher: a repository
/// that is not a local directory, or a `ref` or `shallow` without a `rev`.
/// The other local references are read in place (`scm_flake`).
fn git_is_fetched(input: &source::Attrs) -> bool {
    let url = source::str_attr(input, "url").unwrap_or("");
    let local = flakeref::file_url_path(url).is_some_and(|r| r.starts_with('/'));
    !local
        || (!input.contains_key("rev") && ["ref", "shallow"].iter().any(|k| input.contains_key(*k)))
}

/// The flake in `dir` of the tree that a fetcher gave for `input`.
fn fetched_flake(
    ev: &mut Evaluator,
    input: source::Attrs,
    mut root: source::Tree,
    dir: String,
) -> EvalResult<Word> {
    root.subdir = dir;
    let fr = FlakeRef {
        dir: PathBuf::from(root.path.to_full_string()),
        source: SourceRef::Locked(input),
        attr: Vec::new(),
        probed: false,
        lock: None,
    };
    let loaded = load_flake_tree(ev, &fr, root, false, true)?;
    ev.force(loaded.result)
}

/// An error outside the evaluator as an evaluation error at `pos`.
pub(crate) fn eval_error(e: Error, pos: Pos) -> Box<EvalError> {
    let kind = match e {
        Error::Unsupported(_) => ErrorKind::Unsupported,
        _ => ErrorKind::Eval,
    };
    EvalError::boxed(kind, e.to_string(), pos)
}

/// Evaluates the flake and selects `attr` from its outputs (or returns the
/// outputs attrset for an empty path).
pub fn eval_flake(ev: &mut Evaluator, fr: &FlakeRef) -> EvalResult<Word> {
    let loaded = eval_flake_loaded(ev, fr)?;
    select_from_outputs(ev, fr, loaded.outputs)
}

/// `fr.attr` of the flake's `outputs` value, without forcing `sourceInfo`.
/// Nix merges the two, so `outputs` has to be a set for the empty path too.
pub fn select_from_outputs(ev: &mut Evaluator, fr: &FlakeRef, outputs: Word) -> EvalResult<Word> {
    let pos = Pos::NONE;
    ev.force_attrs(outputs, pos, "while evaluating the flake")?;
    let candidates = output_candidates(&fr.attr, ev.current_system());
    for path in &candidates {
        if let Some(v) = select(ev, outputs, path)? {
            return ev.force(v);
        }
    }
    let names: Vec<String> = candidates
        .iter()
        .map(|p| format!("'{}'", p.join(".")))
        .collect();
    let shown = match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.concat(),
    };
    Err(EvalError::boxed(
        ErrorKind::MissingAttr,
        format!(
            "flake '{}' does not provide attribute {shown}",
            fr.dir.display()
        ),
        pos,
    ))
}

/// installable-flake.cc:getActualAttrPaths: `packages.<system>.`, then
/// `legacyPackages.<system>.`, then the path itself; a leading `.` names
/// the path from the root only. The empty path is the outputs.
fn output_candidates(attr: &[String], system: &str) -> Vec<Vec<String>> {
    match attr.split_first() {
        None => vec![Vec::new()],
        Some((first, rest)) if first.is_empty() => vec![rest.to_vec()],
        Some(_) => ["packages", "legacyPackages"]
            .iter()
            .map(|set| {
                let mut p = vec![set.to_string(), system.to_string()];
                p.extend_from_slice(attr);
                p
            })
            .chain([attr.to_vec()])
            .collect(),
    }
}

/// eval-cache.cc:AttrCursor::findAlongAttrPath: walks `path` from `v`, forcing each
/// step; `None` when a step is missing or the value at a step is not an attrset.
pub fn select(ev: &mut Evaluator, mut v: Word, path: &[String]) -> EvalResult<Option<Word>> {
    for name in path {
        let forced = ev.force(v)?;
        let Some(attrs) = forced.as_attrs() else {
            return Ok(None);
        };
        let sym = ev.sym(name.as_bytes());
        let Some(a) = attrs.get(sym) else {
            return Ok(None);
        };
        v = a.cell.get();
    }
    Ok(Some(v))
}

/// flake.cc:getFlake applies self attributes to the *locked* reference: a
/// clean checkout already has a revision; a dirty checkout keeps its files.
fn refetch_self(
    ev: &mut Evaluator,
    fr: &FlakeRef,
    root: &source::Tree,
    decl: Word,
    pos: Pos,
) -> EvalResult<Option<source::Tree>> {
    let decl = ev.force_attrs(decl, pos, "while evaluating 'inputs.self'")?;
    let git = source::str_attr(&root.attrs, "type") == Some("git");
    let mut attrs = root.attrs.clone();
    for a in decl.iter() {
        let name = match ev.interner.name(a.sym) {
            b"lfs" => "lfs",
            b"submodules" => "submodules",
            name => bail!(
                ErrorKind::Eval,
                a.pos,
                "flake 'self' attribute '{}' is not supported",
                String::from_utf8_lossy(name)
            ),
        };
        let value = a.cell.get();
        if !git
            && !value.is_thunk()
            && (value.as_string().is_some() || value.as_int().is_some_and(|n| n >= 0))
        {
            continue;
        }
        let flag = match value {
            Word::TRUE => true,
            Word::FALSE => false,
            _ => bail!(
                ErrorKind::Eval,
                a.pos,
                "input attribute '{name}' is not a Boolean"
            ),
        };
        attrs.insert(name.into(), AttrVal::Bool(flag));
    }
    if !git || attrs == root.attrs {
        return Ok(None);
    }
    if let SourceRef::Locked(input) = &fr.source {
        // the reference `get_flake` fetched, again with the flags, at the
        // commit the first fetch gave
        let mut input = input.clone();
        for k in ["lfs", "submodules"] {
            input.extend(attrs.get(k).map(|v| (k.to_string(), v.clone())));
        }
        if let Some(rev) = root.rev() {
            input.insert("rev".into(), AttrVal::Str(rev.to_string()));
        }
        let mut tree = fetch_git::unhashed(ev, input, false, pos)?;
        tree.subdir.clone_from(&root.subdir);
        return Ok(Some(tree));
    }
    let (repo, shallow) = match &fr.source {
        SourceRef::Tracked { root, .. } | SourceRef::Submodules { root, .. } => (root, false),
        SourceRef::Commit {
            root,
            shallow,
            r#ref,
            ..
        } => {
            if let Some(name) = r#ref {
                attrs.insert("ref".into(), AttrVal::Str(name.clone()));
            }
            (root, *shallow)
        }
        _ => return Ok(None),
    };
    if source::lacks_meta(ev, root) {
        let meta = source::force_lazy_meta(ev, &root.path, pos)?;
        if let Some(rev) = meta.rev.filter(|_| !meta.dirty) {
            attrs.insert("rev".into(), AttrVal::Str(rev));
        }
    }
    if source::str_attr(&attrs, "rev").is_none() {
        let submodules = source::bool_attr(&attrs, "submodules").unwrap_or(false);
        if submodules == source::bool_attr(&root.attrs, "submodules").unwrap_or(false) {
            return Ok(None);
        }
        let scm = source::scm::named("git").expect("Git source");
        return source::lazy_tracked_source(ev, scm, repo, &root.subdir, submodules, pos).map(Some);
    }
    let url = source::str_attr(&attrs, "url").expect("Git source URL");
    let _entered = ev.session().enter();
    let mut tree = fetch_git::from_commit(ev, &attrs, url, Some(repo), pos)?;
    if shallow {
        tree.counter = None;
    }
    tree.subdir.clone_from(&root.subdir);
    Ok(Some(tree))
}

/// flake.cc:readFlake: `flake.nix` has only the attributes Nix knows, and a
/// `description` that is a string without being evaluated.
fn check_schema(ev: &mut Evaluator, attrs: &'static AttrsObj) -> EvalResult<()> {
    for a in attrs.iter() {
        let name = ev.interner.name(a.sym);
        if !matches!(name, b"description" | b"inputs" | b"outputs" | b"nixConfig") {
            bail!(
                ErrorKind::Eval,
                a.pos,
                "flake has an unsupported attribute '{}'",
                String::from_utf8_lossy(name)
            );
        }
        let v = a.cell.get();
        if name == b"description" && (v.is_thunk() || v.as_string().is_none()) {
            bail!(
                ErrorKind::Eval,
                a.pos,
                "expected a string but got {}",
                literal_type(v)
            );
        }
    }
    Ok(())
}

/// What flake.cc calls a value it does not evaluate.
fn literal_type(v: Word) -> &'static str {
    match v.is_thunk() {
        true => "a thunk",
        false => v.value_type().name(),
    }
}

/// Every input flake.nix declares, except the root tree options in
/// `inputs.self`, must have a lock entry.
fn check_declared_inputs(
    ev: &mut Evaluator,
    attrs: &'static AttrsObj,
    inputs: Option<&'static AttrsObj>,
    lock: &lock::Lock,
    pos: Pos,
) -> EvalResult<()> {
    let self_sym = ev.sym(b"self");
    // before 'outputs' is forced, which can evaluate a computed declaration
    if let Some(inputs) = inputs {
        check_inputs(ev, lock, &lock.root, "", inputs, pos)?;
    }
    let mut declared = Vec::new();
    if let Some(a) = inputs {
        declared.extend(a.iter().filter(|a| a.sym != self_sym).map(|a| (a.sym, "")));
    }
    if let Some(outputs) = attrs.get(ev.sym(b"outputs")) {
        let outputs = ev.force(outputs.cell.get())?;
        if let Value::Lambda(l) = outputs.view()
            && let ParamIr::Formals { formals, .. } = &l.lam.param
        {
            let implicit = ", an argument of 'outputs' that Nix looks up in the flake registry,";
            declared.extend(
                formals
                    .iter()
                    .filter(|f| f.sym != self_sym)
                    .map(|f| (f.sym, implicit)),
            );
        }
    }
    for (sym, how) in declared {
        let name = ev.interner.name(sym);
        if !lock.has_root_input(name) {
            return Err(EvalError::boxed(
                ErrorKind::Unsupported,
                format!(
                    "{LOCK_ERROR} (input '{}'{how} has no lock entry)",
                    String::from_utf8_lossy(name)
                ),
                pos,
            ));
        }
    }
    Ok(())
}

/// flake.cc:computeLocks keeps a lock entry only while `flake.nix`, with
/// the overrides in it, still asks for it. Only the root's `flake.nix` is
/// read, so a stale `follows` that an input's own flake declares passes.
fn check_inputs(
    ev: &mut Evaluator,
    lock: &lock::Lock,
    node: &str,
    path: &str,
    inputs: &'static AttrsObj,
    pos: Pos,
) -> EvalResult<()> {
    for a in inputs.iter() {
        let name = String::from_utf8_lossy(ev.interner.name(a.sym)).into_owned();
        if name == "self" {
            if path.is_empty() {
                continue;
            }
            return Err(EvalError::boxed(
                ErrorKind::Eval,
                "'self' input attribute not allowed",
                a.pos,
            ));
        }
        let at = if path.is_empty() {
            name.clone()
        } else {
            format!("{path}/{name}")
        };
        let decl = ev.force_attrs(a.cell.get(), pos, "while evaluating a flake input")?;
        // flake.cc:parseFlakeInput reads an attribute without evaluating it
        for d in decl.iter() {
            if d.cell.get().is_thunk() && ev.interner.name(d.sym) != b"inputs" {
                bail!(
                    ErrorKind::Eval,
                    d.pos,
                    "expected a string or a path but got a thunk"
                );
            }
        }
        let mut get = |k: &[u8]| decl.get(ev.sym(k)).map(|x| x.cell.get());
        let (url, follows, sub) = (get(b"url"), get(b"follows"), get(b"inputs"));
        let typed = get(b"type").is_some();
        let is_ref = url.is_some() || typed;
        let want = match (follows, url) {
            (Some(_), _) if is_ref => {
                let m = format!(
                    "flake input '{at}' has both a flake reference and a follows attribute"
                );
                return Err(EvalError::boxed(ErrorKind::Eval, m, pos));
            }
            (Some(f), _) => {
                let f = ev.force_string_no_ctx(f, pos, "while evaluating a follows attribute")?;
                let f = String::from_utf8_lossy(f);
                Declared::Follows(
                    f.split('/')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                )
            }
            (None, _) if typed => declared_attrs(ev, decl)?,
            (None, Some(u)) => {
                let require_tree = match get(b"flake") {
                    Some(flag) => {
                        ev.force_bool(flag, pos, "while evaluating the 'flake' input attribute")?
                    }
                    None => true,
                };
                declared_ref(ev, u, require_tree)?
            }
            (None, None) => Declared::Unknown,
        };
        if let Some(why) = lock.disagrees(node, &name, &want) {
            let m = format!("{LOCK_ERROR} (input '{at}' {why}, not in flake.lock)");
            return Err(EvalError::boxed(ErrorKind::Unsupported, m, pos));
        }
        if let Some(sub) = sub
            && let Some(child) = lock.child(node, &name)
        {
            let sub = ev.force_attrs(sub, pos, "while evaluating the 'inputs' of a flake input")?;
            check_inputs(ev, lock, child, &at, sub, pos)?;
        }
    }
    Ok(())
}

/// flake.cc:parseFlakeInput with a `type`: every attribute is one of the
/// reference, and `url` is not a flake reference. An attribute that is not
/// a string, a boolean or a natural number is not compared.
fn declared_attrs(ev: &mut Evaluator, decl: &'static AttrsObj) -> EvalResult<Declared> {
    let mut original = serde_json::Map::new();
    for a in decl.iter() {
        let k = String::from_utf8_lossy(ev.interner.name(a.sym)).into_owned();
        if ["flake", "inputs", "follows"].contains(&k.as_str()) {
            continue;
        }
        let v = match ev.force(a.cell.get())?.view() {
            Value::String(s) => match str::from_utf8(s.bytes) {
                Ok(s) => serde_json::Value::String(s.into()),
                Err(_) => return Ok(Declared::Unknown),
            },
            Value::Bool(b) => serde_json::Value::Bool(b),
            Value::Int(n) if n >= 0 => serde_json::Value::from(n),
            _ => return Ok(Declared::Unknown),
        };
        // flakeref.cc:toAttrs leaves out an empty `dir`
        if k == "dir" && v == "" {
            continue;
        }
        original.insert(k, v);
    }
    let str_of = |m: &serde_json::Map<_, serde_json::Value>, k: &str| {
        m.get(k).and_then(|v| v.as_str()).map(str::to_owned)
    };
    let shown = str_of(&original, "url").unwrap_or_default();
    // git.cc:inputFromAttrs stores the url that fixGitURL gives
    if str_of(&original, "type").as_deref() == Some("git") {
        match flakeref::fix_git_url(&shown) {
            Ok(u) => original.insert("url".into(), u.into()),
            Err(_) => return Ok(Declared::Unknown),
        };
    }
    Ok(Declared::Ref(shown, original))
}

/// A url string as the lock's `original` holds it; a path value or a url
/// of a form iets does not support is not compared.
fn declared_ref(ev: &mut Evaluator, url: Word, require_tree: bool) -> EvalResult<Declared> {
    let Value::String(s) = ev.force(url)?.view() else {
        return Ok(Declared::Unknown);
    };
    let url = String::from_utf8_lossy(s.bytes).into_owned();
    let mut p = match flakeref::parse_with_tree(&url, require_tree) {
        Ok(p) => p,
        // Nix refuses the url before it reads the lock
        Err(e @ Error::Flake(_)) => return Err(eval_error(e, Pos::NONE)),
        Err(_) => return Ok(Declared::Unknown),
    };
    if !p.dir.is_empty() {
        p.input
            .insert("dir".into(), AttrVal::Str(mem::take(&mut p.dir)));
    }
    let original = p
        .input
        .into_iter()
        .map(|(k, v)| {
            let v = match v {
                AttrVal::Str(s) => serde_json::Value::String(s),
                AttrVal::Bool(b) => serde_json::Value::Bool(b),
                AttrVal::Int(n) => serde_json::Value::from(n),
            };
            (k, v)
        })
        .collect();
    Ok(Declared::Ref(url, original))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::internal_string;
    use std::fs;

    use crate::source::scm;
    use crate::store::nar::tests::{Tree, tree};
    use rstest::rstest;

    #[cfg(unix)]
    use crate::eval::EvalConfig;
    #[cfg(unix)]
    use crate::git::tests::run as git;
    #[cfg(unix)]
    use crate::store::hash::HashAlgo;
    #[cfg(unix)]
    use crate::store::nar;
    #[cfg(unix)]
    use crate::trace::validate::validate;
    #[cfg(unix)]
    use crate::trace::{Obs, Query};
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn attr_paths() {
        assert_eq!(
            parse_attr_path("devShells.x86_64-linux.default.drvPath").unwrap(),
            ["devShells", "x86_64-linux", "default", "drvPath"]
        );
        assert_eq!(
            parse_attr_path("packages.\"x86_64-linux\".\"a.b\"").unwrap(),
            ["packages", "x86_64-linux", "a.b"]
        );
        assert_eq!(parse_attr_path("").unwrap(), Vec::<String>::new());
        assert!(parse_attr_path("a.\"b").is_err());
        let typed = argv::encode("a.\u{10FF80}".into());
        assert_eq!(parse_attr_path(&typed).unwrap(), ["a", "\u{10FF80}"]);
    }

    #[rstest]
    fn refs_resolve_against_cwd_and_home(#[from(tree)] d: Tree) {
        fs::write(d.join("flake.nix"), b"{ outputs = _: {}; }").unwrap();
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("sub/flake.nix"), b"{ outputs = _: {}; }").unwrap();
        let cwd = &sys::path_to_internal(&d);
        let r = parse_flake_ref(".#a.b", cwd, None).unwrap();
        assert_eq!(r.dir, *d);
        assert_eq!(r.source, SourceRef::Path(d.clone()));
        assert_eq!(r.attr, ["a", "b"]);
        let r = parse_flake_ref("./sub", cwd, None).unwrap();
        assert_eq!(r.dir, d.join("sub"));
        assert!(r.attr.is_empty());
        let r = parse_flake_ref("~/sub#", b"/", Some(cwd)).unwrap();
        assert_eq!(r.dir, d.join("sub"));
        assert!(parse_flake_ref("./missing", cwd, None).is_err());
        let unsupported = |r: &str| match parse_flake_ref(r, cwd, None) {
            Err(Error::Unsupported(m)) => m,
            other => panic!("{r}: {other:?}"),
        };
        for r in [
            "github:a/b#x",
            "git+https://x.org/a",
            "https://x.org/a.tar.gz#x",
        ] {
            assert!(unsupported(r).contains("only local paths"), "{r}");
        }
        assert!(unsupported(".?dir=sub").contains("query parameters"));
        assert!(unsupported("path:./sub?submodules=1").contains("query parameters"));
        assert!(unsupported(".?submodules=1").contains("local Git checkout"));
        assert!(unsupported("hg+https://x.org/a#x").contains("not supported"));
        assert!(matches!(
            parse_flake_ref("./x#%zz", cwd, None),
            Err(Error::Flake(_))
        ));
        assert_eq!(
            parse_flake_ref("path:./sub", cwd, None).unwrap().dir,
            d.join("sub")
        );
        for r in [
            "nixpkgs#hello",
            "nixpkgs/nixos-24.05#x",
            "flake:nixpkgs",
            "sub#x",
        ] {
            assert!(unsupported(r).contains("flake registry references"), "{r}");
        }

        assert!(is_flake_ref(&format!("{}/sub", d.display())));
        assert!(!is_flake_ref("x.nix"));
        // a pinned checkout, as CI names it, needs no `#`
        assert!(is_flake_ref("git+file:///repo?ref=HEAD&rev=0&shallow=1"));
        assert!(!is_flake_ref("hg+file:///repo"));
    }

    #[rstest]
    fn a_pinned_checkout_is_its_revision(#[from(tree)] d: Tree) {
        fs::write(d.join("flake.nix"), b"{ outputs = _: {}; }").unwrap();
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("sub/flake.nix"), b"{ outputs = _: {}; }").unwrap();
        fs::create_dir_all(d.join(".git")).unwrap();
        let rev = "0".repeat(39) + "1";
        let git = scm::named("git").unwrap();
        let url = format!("git+file://{}", internal_string(&d));

        let r = parse_flake_ref(&format!("{url}?ref=HEAD&rev={rev}#a"), b"/", None).unwrap();
        assert_eq!(r.dir, *d);
        assert_eq!(r.attr, ["a"]);
        assert_eq!(
            r.source,
            SourceRef::Commit {
                scm: git,
                root: d.clone(),
                rev: rev.clone(),
                r#ref: Some("HEAD".into()),
                subdir: String::new(),
                shallow: false,
            }
        );

        // `dir` is the flake inside the tree, and the tree stays the root
        let r = parse_flake_ref(&format!("{url}?rev={rev}&dir=sub"), b"/", None).unwrap();
        assert_eq!(r.dir, d.join("sub"));
        assert_eq!(
            r.source,
            SourceRef::Commit {
                scm: git,
                root: d.clone(),
                rev,
                r#ref: None,
                subdir: "sub".to_string(),
                shallow: false,
            }
        );

        // no rev: the working tree, as a plain path resolves to
        let r = parse_flake_ref(&url, b"/", None).unwrap();
        assert_eq!(
            r.source,
            SourceRef::Tracked {
                scm: git,
                root: d.clone(),
                subdir: String::new(),
            }
        );

        let unsupported = |r: &str| match parse_flake_ref(r, b"/", None) {
            Err(Error::Unsupported(m)) => m,
            other => panic!("{r}: {other:?}"),
        };
        assert!(unsupported(&format!("{url}?ref=main")).contains("no 'rev'"));
        assert!(unsupported(&format!("{url}?shallow=1")).contains("no 'rev'"));
        assert!(unsupported(&format!("{url}?submodules=1")).contains("'submodules'"));
        assert!(unsupported("git+https://x.org/a").contains("only local paths"));

        // a rev that is not one says so, instead of the repository reporting
        // that it has no revision ''
        let bad = |r: &str| match parse_flake_ref(r, b"/", None) {
            Err(Error::Flake(m)) => m,
            other => panic!("{r}: {other:?}"),
        };
        for r in ["", "HEAD", "0123", &"z".repeat(40)] {
            let m = bad(&format!("{url}?rev={r}"));
            assert!(m.contains("is not a revision"), "{r}: {m}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn lazy_path_root_hashes_only_when_forced_and_tracks_touched_files() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("fl");
        let outside = d.path().join("outside.txt");
        fs::write(&outside, b"secret").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("sub/a"), b"hello").unwrap();
        fs::write(root.join("sub/b"), b"world").unwrap();
        fs::write(root.join("sub/a.nix"), "\"hello\"").unwrap();
        fs::write(root.join("sub/b.nix"), "\"world\"").unwrap();
        symlink("a", root.join("sub/link")).unwrap();
        symlink("a.nix", root.join("sub/nix")).unwrap();
        symlink("../outside.txt", root.join("escape")).unwrap();
        fs::write(root.join("other/unused"), b"v1").unwrap();
        fs::write(root.join(".git/blob"), b"ignored").unwrap();
        fs::write(
            root.join("flake.nix"),
            r#"{
  outputs = { self }: {
    read = builtins.readFile ./sub/a;
    linked = builtins.readFile ./sub/link;
    imported = import ./sub/nix;
    rel = builtins.replaceStrings [ (toString ./.) ] [ "" ] (toString ./sub);
    subCopy = "${./sub}";
    subPath = builtins.path { path = ./sub; name = "sub"; };
    filtered = builtins.path {
      path = ./.;
      name = "only-a";
      filter = p: _: p == toString ./sub || p == toString ./sub/a;
    };
    esc = builtins.readFile ./escape;
    out = self.outPath;
    nar = self.narHash;
    dotCopy = "${./.}";
    bpDot = builtins.path { path = ./.; };
    bpFilter = builtins.path { path = ./.; filter = _: _: true; };
    fsDot = builtins.filterSource (_: _: true) ./.;
  };
}
"#,
        )
        .unwrap();
        let flake = format!("path:{}", internal_string(&root));
        let eval_attr = |ev: &mut Evaluator, attr: &str| {
            let fr = parse_flake_ref(&format!("{flake}#{attr}"), b"/", None).unwrap();
            eval_flake(ev, &fr)
        };

        let mut ev = EvalConfig::new().pure(true).trace(true).build();
        for attr in ["read", "linked", "rel", "subCopy", "subPath", "filtered"] {
            let w = eval_attr(&mut ev, attr).unwrap();
            assert!(w.as_string().is_some(), "{attr}");
        }
        assert_eq!(ev.counts().root_hashes, 0);
        assert!(eval_attr(&mut ev, "esc").is_err());
        assert_eq!(ev.counts().root_hashes, 0);

        let mut obs = ev.trace().take();
        assert!(
            !obs.iter().any(|o| matches!(o, Obs::File { path, .. } if path.ends_with(b"unused") || path.ends_with(b"blob"))),
            "untouched files were observed: {obs:?}"
        );
        // Editing an untouched sibling file keeps the read set valid.
        fs::write(root.join("other/unused"), b"v2").unwrap();
        assert!(validate(&mut obs, 1).is_ok());

        // Retargeting a symlink inside a lazy root invalidates the read set.
        for (attr, link, to) in [("linked", "link", "b"), ("imported", "nix", "b.nix")] {
            let mut link_ev = EvalConfig::new().pure(true).trace(true).build();
            let w = eval_attr(&mut link_ev, attr).unwrap();
            assert_eq!(w.as_string().unwrap().bytes, b"hello");
            let mut link_obs = link_ev.trace().take();
            assert!(validate(&mut link_obs, 1).is_ok());
            fs::remove_file(root.join("sub").join(link)).unwrap();
            symlink(to, root.join("sub").join(link)).unwrap();
            assert!(validate(&mut link_obs, 1).is_err(), "{attr}");
        }

        // Forcing outPath, narHash, "${./.}", and unnamed builtins.path hashes once
        // and matches the eager NAR hash.
        let mut force_ev = EvalConfig::new().pure(true).build();
        let want_hash = nar::nar_hash(&root).unwrap();
        let want_sp = treestore::store_path("source", &want_hash).unwrap();
        let want_dot = treestore::store_path(want_sp.base_name(), &want_hash).unwrap();
        let out = eval_attr(&mut force_ev, "out").unwrap();
        let nar_w = eval_attr(&mut force_ev, "nar").unwrap();
        let dot = eval_attr(&mut force_ev, "dotCopy").unwrap();
        assert_eq!(
            out.as_string().unwrap().bytes,
            want_sp.to_full_string().as_bytes()
        );
        assert_eq!(
            nar_w.as_string().unwrap().bytes,
            want_hash.to_sri().as_bytes()
        );
        assert_eq!(
            dot.as_string().unwrap().bytes,
            want_dot.to_full_string().as_bytes()
        );
        for attr in ["bpDot", "bpFilter", "fsDot"] {
            let copy = eval_attr(&mut force_ev, attr).unwrap();
            let want = want_dot.to_full_string();
            assert_eq!(copy.as_string().unwrap().bytes, want.as_bytes(), "{attr}");
        }
        assert_eq!(force_ev.counts().root_hashes, 1);
    }

    #[cfg(unix)]
    #[test]
    fn lazy_tracked_root_defers_status_and_hides_deleted_dirs() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        fs::create_dir_all(root.join("gone")).unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("sub/a"), b"ok").unwrap();
        fs::write(root.join("other/b"), b"v1").unwrap();
        fs::write(root.join("gone/x"), b"bye").unwrap();
        fs::write(
            root.join("flake.nix"),
            r#"{
  outputs = { self }: {
    a = builtins.readFile ./sub/a;
    ls = builtins.toJSON (builtins.attrNames (builtins.readDir ./.));
    headRev = self.rev or self.dirtyRev;
    nar = self.narHash;
    root = self.outPath;
    untracked = builtins.readFile ./untracked.txt;
  };
}
"#,
        )
        .unwrap();
        fs::write(
            root.join("pkg/flake.nix"),
            "{ outputs = _: { v = builtins.readFile ../sub/a; }; }\n",
        )
        .unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "init"]);
        fs::write(root.join("untracked.txt"), b"nope").unwrap();

        let url = format!("git+file://{}", internal_string(root));
        let mut ev = EvalConfig::new().pure(true).trace(true).build();
        let fr = parse_flake_ref(&format!("{url}#a"), b"/", None).unwrap();
        let w = eval_flake(&mut ev, &fr).unwrap();
        assert_eq!(w.as_string().unwrap().bytes, b"ok");
        assert_eq!(ev.counts().root_hashes, 0);
        let mut obs = ev.trace().take();
        assert!(
            !obs.iter().any(|o| matches!(
                o,
                Obs::Cmd {
                    query: Query::GitStatus | Query::GitStatusAlone | Query::GitHead,
                    ..
                }
            )),
            "status/HEAD ran without forcing self: {obs:?}"
        );
        // Editing an unrelated tracked file keeps the read set valid.
        fs::write(root.join("other/b"), b"v2").unwrap();
        assert!(validate(&mut obs, 1).is_ok());

        // Subdir flake stays lazy and untracked file stays blocked.
        let mut sub_ev = EvalConfig::new().pure(true).build();
        let fr = parse_flake_ref(&format!("{url}?dir=pkg#v"), b"/", None).unwrap();
        assert_eq!(
            eval_flake(&mut sub_ev, &fr)
                .unwrap()
                .as_string()
                .unwrap()
                .bytes,
            b"ok"
        );
        assert_eq!(sub_ev.counts().root_hashes, 0);
        let fr = parse_flake_ref(&format!("{url}#untracked"), b"/", None).unwrap();
        let err = eval_flake(&mut sub_ev, &fr).unwrap_err();
        assert!(err.msg.contains("is not tracked by Git"), "{}", err.msg);

        // Removing the only tracked file in gone/ hides gone/ from readDir,
        // and forcing self.dirtyRev still does not hash the whole root.
        fs::remove_file(root.join("gone/x")).unwrap();
        let mut del_ev = EvalConfig::new().pure(true).build();
        let fr = parse_flake_ref(&format!("{url}#ls"), b"/", None).unwrap();
        let ls = eval_flake(&mut del_ev, &fr).unwrap();
        assert_eq!(
            ls.as_string().unwrap().bytes,
            br#"["flake.nix","other","pkg","sub"]"#
        );
        let fr = parse_flake_ref(&format!("{url}#headRev"), b"/", None).unwrap();
        let rev = eval_flake(&mut del_ev, &fr).unwrap();
        assert!(rev.as_string().unwrap().bytes.ends_with(b"-dirty"));
        assert_eq!(del_ev.counts().root_hashes, 0);
        let fr = parse_flake_ref(&format!("{url}#nar"), b"/", None).unwrap();
        assert!(eval_flake(&mut del_ev, &fr).is_ok());
        // a second load of the flake keeps the hash of the first
        let fr = parse_flake_ref(&format!("{url}#root"), b"/", None).unwrap();
        assert!(eval_flake(&mut del_ev, &fr).is_ok());
        assert_eq!(del_ev.counts().root_hashes, 1);

        // Nor is there a tracked file below a link that took a directory's place.
        fs::write(root.join("sub/b"), b"untracked").unwrap();
        fs::remove_dir_all(root.join("other")).unwrap();
        symlink("sub", root.join("other")).unwrap();
        let mut link_ev = EvalConfig::new().pure(true).build();
        let fr = parse_flake_ref(&format!("{url}#ls"), b"/", None).unwrap();
        let ls = eval_flake(&mut link_ev, &fr).unwrap();
        assert_eq!(
            ls.as_string().unwrap().bytes,
            br#"["flake.nix","pkg","sub"]"#
        );

        // `inputs.self` asks for the metadata early, and `self` still has it.
        fs::write(
            root.join("flake.nix"),
            "{ inputs.self.submodules = false; outputs = { self }: { v = self.dirtyRev + self.lastModifiedDate; }; }\n",
        )
        .unwrap();
        let mut self_ev = EvalConfig::new().pure(true).build();
        let fr = parse_flake_ref(&format!("{url}#v"), b"/", None).unwrap();
        assert!(eval_flake(&mut self_ev, &fr).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn lazy_commit_root_reads_on_demand_with_zero_observations() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/a"), b"pinned").unwrap();
        fs::write(root.join("sub/b"), b"extra").unwrap();
        symlink("../outside", root.join("esc")).unwrap();
        fs::write(
            root.join("flake.nix"),
            r#"{
  outputs = { self }: {
    a = builtins.readFile ./sub/a;
    subCopy = "${./sub}";
    filtered = builtins.path {
      path = ./sub;
      name = "only-a";
      filter = p: _: p == toString ./sub/a;
    };
    esc = builtins.readFile ./esc;
    headRev = self.rev;
    nar = self.narHash;
    out = self.outPath;
  };
}
"#,
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        let rev = git(&root, &["rev-parse", "HEAD"]);
        let (want_hash, _) = nar::nar_hash_filtered(&root, HashAlgo::Sha256, &mut |p, _| {
            p.file_name().is_none_or(|n| n != ".git")
        })
        .unwrap();
        // Mutate the working tree after committing to prove reads come from rev.
        fs::write(root.join("sub/a"), b"dirty").unwrap();

        let url = format!("git+file://{}?rev={rev}", internal_string(&root));
        let mut ev = EvalConfig::new().pure(true).trace(true).build();
        for (attr, want) in [
            ("a", Some(b"pinned".as_slice())),
            ("headRev", Some(rev.as_bytes())),
            ("subCopy", None),
            ("filtered", None),
        ] {
            let fr = parse_flake_ref(&format!("{url}#{attr}"), b"/", None).unwrap();
            let w = eval_flake(&mut ev, &fr).unwrap();
            if let Some(want) = want {
                assert_eq!(w.as_string().unwrap().bytes, want, "{attr}");
            }
        }
        assert_eq!(ev.counts().root_hashes, 0);
        let fr = parse_flake_ref(&format!("{url}#esc"), b"/", None).unwrap();
        assert!(eval_flake(&mut ev, &fr).is_err());
        assert!(
            ev.trace().take().is_empty(),
            "immutable commit recorded observations"
        );

        let fr = parse_flake_ref(&format!("{url}#nar"), b"/", None).unwrap();
        let got = eval_flake(&mut ev, &fr).unwrap();
        assert_eq!(
            got.as_string().unwrap().bytes,
            want_hash.to_sri().as_bytes()
        );
        assert_eq!(ev.counts().root_hashes, 1);
    }

    #[cfg(unix)]
    #[test]
    fn lazy_fetch_tree_fetch_git_and_get_flake() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("default.nix"), b"\"from-default\"\n").unwrap();
        fs::write(
            root.join("flake.nix"),
            b"{ outputs = { self }: { v = \"ok\"; }; }\n",
        )
        .unwrap();
        fs::write(root.join("ignored.txt"), b"drop me\n").unwrap();
        fs::write(root.join(".gitattributes"), b"ignored.txt export-ignore\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        let rev = git(&root, &["rev-parse", "HEAD"]);
        let p = internal_string(&root);

        let eval_str = |ev: &mut Evaluator, expr: &str| -> String {
            let w = ev.eval_string(expr, b"/").unwrap();
            let w = ev.force(w).unwrap();
            String::from_utf8(w.as_string().unwrap().bytes.to_vec()).unwrap()
        };
        let eval_bool = |ev: &mut Evaluator, expr: &str| -> Word {
            let w = ev.eval_string(expr, b"/").unwrap();
            ev.force(w).unwrap()
        };

        // 1. fetchTree (path) and getFlake (path:) stay lazy on import/readDir/pathExists.
        let mut ev = EvalConfig::new().pure(false).build();
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(r#"import (builtins.fetchTree {{ type = "path"; path = "{p}"; }})"#)
            ),
            "from-default"
        );
        assert_eq!(
            eval_bool(
                &mut ev,
                &format!(
                    r#"(builtins.readDir (builtins.fetchTree {{ type = "path"; path = "{p}"; }})) ? "default.nix""#
                )
            ),
            Word::TRUE
        );
        assert_eq!(
            eval_bool(
                &mut ev,
                &format!(
                    r#"builtins.pathExists (builtins.fetchTree {{ type = "path"; path = "{p}"; }})"#
                )
            ),
            Word::TRUE
        );
        assert_eq!(
            eval_str(&mut ev, &format!(r#"(builtins.getFlake "path:{p}").v"#)),
            "ok"
        );
        assert_eq!(ev.counts().root_hashes, 0);

        // Forcing toPath yields the real content-addressed store path.
        let path_hash = nar::nar_hash(&root).unwrap();
        let want_path_sp = treestore::store_path("source", &path_hash).unwrap();
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(
                    r#"builtins.toPath (builtins.fetchTree {{ type = "path"; path = "{p}"; }})"#
                )
            ),
            want_path_sp.to_full_string()
        );
        assert_eq!(ev.counts().root_hashes, 1);

        // Wrong narHash on fetchTree fails immediately.
        let bad = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let err = ev
            .eval_string(
                &format!(
                    r#"(builtins.fetchTree {{ type = "path"; path = "{p}"; narHash = "{bad}"; }}).lastModified"#
                ),
                b"/",
            )
            .and_then(|w| ev.force(w))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::HashMismatch);

        // 2. fetchTree (local git commit) and fetchGit (commit with exportIgnore = false) stay lazy.
        let mut ev = EvalConfig::new().pure(false).build();
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(
                    r#"(builtins.fetchTree {{ type = "git"; url = "file://{p}"; rev = "{rev}"; }}).rev"#
                )
            ),
            rev
        );
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(
                    r#"import (builtins.fetchGit {{ url = "file://{p}"; rev = "{rev}"; exportIgnore = false; name = "custom"; }})"#
                )
            ),
            "from-default"
        );
        assert_eq!(ev.counts().root_hashes, 0);
        let (git_hash, _) = nar::nar_hash_filtered(&root, HashAlgo::Sha256, &mut |q, _| {
            q.file_name().is_none_or(|n| n != ".git")
        })
        .unwrap();
        let want_custom = treestore::store_path("custom", &git_hash).unwrap();
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(
                    r#""${{builtins.fetchGit {{ url = "file://{p}"; rev = "{rev}"; exportIgnore = false; name = "custom"; }}}}""#
                )
            ),
            want_custom.to_full_string()
        );
        assert_eq!(ev.counts().root_hashes, 1);

        // 3. fetchGit on a local working tree respects default exportIgnore = true,
        //    custom name, and emptyRevFallback while staying lazy until outPath is forced.
        fs::write(root.join("default.nix"), b"\"dirty-default\"\n").unwrap();
        let mut ev = EvalConfig::new().pure(false).build();
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(r#"import (builtins.fetchGit {{ url = "file://{p}"; name = "wt"; }})"#)
            ),
            "dirty-default"
        );
        assert_eq!(
            eval_bool(
                &mut ev,
                &format!(
                    r#"(builtins.readDir (builtins.fetchGit {{ url = "file://{p}"; name = "wt"; }})) ? "ignored.txt""#
                )
            ),
            Word::FALSE
        );
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(r#"(builtins.fetchGit {{ url = "file://{p}"; name = "wt"; }}).rev"#)
            ),
            "0000000000000000000000000000000000000000"
        );
        assert_eq!(ev.counts().root_hashes, 0);
        let (wt_hash, _) = nar::nar_hash_filtered(&root, HashAlgo::Sha256, &mut |q, _| {
            q.file_name()
                .is_none_or(|n| n != ".git" && n != "ignored.txt")
        })
        .unwrap();
        let want_wt = treestore::store_path("wt", &wt_hash).unwrap();
        assert_eq!(
            eval_str(
                &mut ev,
                &format!(r#"(builtins.fetchGit {{ url = "file://{p}"; name = "wt"; }}).outPath"#)
            ),
            want_wt.to_full_string()
        );
        assert_eq!(ev.counts().root_hashes, 1);

        // Wrong narHash on fetchGit fails immediately.
        let err = ev
            .eval_string(
                &format!(r#"(builtins.fetchGit {{ url = "file://{p}"; narHash = "{bad}"; }}).rev"#),
                b"/",
            )
            .and_then(|w| ev.force(w))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::HashMismatch);

        // fetchGit commit with default exportIgnore = true still drops ignored.txt.
        assert_eq!(
            eval_bool(
                &mut ev,
                &format!(
                    r#"(builtins.readDir (builtins.fetchGit {{ url = "file://{p}"; rev = "{rev}"; }})) ? "ignored.txt""#
                )
            ),
            Word::FALSE
        );
    }
}
