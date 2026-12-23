//! Locked flakes: `PATH#attr.path` on the command line and
//! `builtins.getFlake`, evaluated through
//! Nix 2.36.0's `call-flake.nix` (embedded verbatim) with `fetchTree` for
//! the locked inputs and the root tree copied like Nix copies it. Only a
//! complete `flake.lock` is accepted, or none for a flake without inputs;
//! nothing is locked or looked up in a registry. See
//! docs/reference/flakes.md.

pub mod flakeref;
pub(crate) mod locker;

use std::path::{Component, Path, PathBuf};
use std::{io, mem, result};

use crate::builtins::fetch::{self, fetch_tree};
use crate::builtins::fetch_git;
use crate::builtins::store_hooks::{self, locate};
use crate::compile;
use crate::compile::ir::ParamIr;
use crate::error::{Error, Result};
use crate::eval::{Error as EvalError, ErrorKind, EvalConfig, EvalResult, Evaluator, Pos, bail};
use crate::ignored;
use crate::runtime::{AttrsObj, Value, Word};
use crate::source::lock::Declared;
use crate::source::{self, AttrVal, SourceRef, lock};
use crate::trace::Kind;
use crate::{argv, log, sys, treestore};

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

impl FlakeRef {
    /// The flake is in a Git working tree.
    pub fn in_git(&self) -> bool {
        match &self.source {
            SourceRef::Tracked { scm, .. } => scm.name() == "git",
            SourceRef::Submodules { .. } => true,
            _ => false,
        }
    }

    /// `dir` holds the `flake.nix` and `flake.lock` of the tree: a
    /// directory or a working tree, not a revision or a fetched tree.
    pub fn in_place(&self) -> bool {
        matches!(
            self.source,
            SourceRef::Path(_) | SourceRef::Tracked { .. } | SourceRef::Submodules { .. }
        )
    }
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

/// Evaluates the top-level flake: the `callFlake` result (`_type`, `inputs`,
/// `outputs`, `sourceInfo` and its fields), as `nix-eval-jobs --flake DIR`
/// walks it.
pub fn eval_flake_value(ev: &mut Evaluator, fr: &FlakeRef) -> EvalResult<Word> {
    load_flake(ev, fr, true)
}

/// `top`: the flake a command names, whose `nixConfig` Nix would apply;
/// `builtins.getFlake` loads one that is not.
fn load_flake(ev: &mut Evaluator, fr: &FlakeRef, top: bool) -> EvalResult<Word> {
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
    let root = source::tree(ev, &fr.source, pos)?;
    load_flake_tree(ev, fr, root, top, true)
}

fn load_flake_tree(
    ev: &mut Evaluator,
    fr: &FlakeRef,
    root: source::Tree,
    top: bool,
    apply_self: bool,
) -> EvalResult<Word> {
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
    let check = |ev: &mut Evaluator, bytes: &[u8]| {
        let lock = lock::check(bytes).map_err(|why| {
            let mut e =
                EvalError::boxed(ErrorKind::Unsupported, format!("{LOCK_ERROR} ({why})"), pos);
            e.hint = why.to_report().hint;
            e
        })?;
        check_declared_inputs(ev, attrs, inputs, &lock, pos)?;
        Ok::<_, Box<EvalError>>(lock)
    };
    // flake.cc:lockFlake: a lock that does not hold what `flake.nix`
    // declares is computed again, in memory
    let (lock_bytes, lock) = match check(ev, &lock_bytes) {
        Ok(lock) => (lock_bytes, lock),
        Err(e)
            if fr.lock.is_none()
                && !(top && ev.flake_lock.no_update)
                && e.kind == ErrorKind::Unsupported =>
        {
            // still unsupported: the locker does not lock every input Nix
            // locks, and classic mode then falls back
            let bytes = relock(ev, fr, &lock_bytes).map_err(|why| {
                EvalError::boxed(ErrorKind::Unsupported, format!("{} ({why})", e.msg), pos)
            })?;
            // the evaluation goes on with the tree it has: in the run that
            // writes the lock, the `self` of Nix is the tree without it
            if top && !ev.flake_lock.no_write {
                write_lock(fr, &bytes);
            }
            let lock = check(ev, &bytes)?;
            (bytes, lock)
        }
        Err(e) => return Err(e),
    };
    for (hash, name) in lock.nar_hash_names() {
        ev.input_names.insert(hash.to_string(), name.to_string());
    }

    let source_info = fetch::emit_tree_attrs(ev, &root, Some("self"), pos)?;
    ev.known.name_flake(&root.path, lock.root.clone());
    if top {
        ev.known.mark_root(&root.path);
    }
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
    let ov = ev.mk_attrs(&mut ov, pos)?;
    let mut overrides = vec![(ev.sym(lock.root.as_bytes()), pos, ov)];
    let overrides = ev.mk_attrs(&mut overrides, pos)?;
    // its own primop, not the one in `builtins`: in classic mode that
    // one is there only with `fetch-tree` or `flakes` (`builtins::exposed`),
    // and `call-flake.nix` needs it either way
    let fetch_sym = ev.sym(b"fetchTree");
    let fetch_tree = ev.arena.mk_primop("fetchTree", 1, fetch_tree, fetch_sym);
    ev.apply(call_flake, &[lock_str, overrides, fetch_tree], pos)
}

/// Writes the lock an evaluation computed. A lock with an unlocked input
/// stays in memory, as in flake.cc. So does one that cannot be written,
/// with a warning: the evaluation needs no file.
fn write_lock(fr: &FlakeRef, lock: &[u8]) {
    let shown = fr.dir.display();
    if let Some(input) = locker::unlocked_input(lock) {
        log::line(&format!(
            "warning: not writing lock file of flake '{shown}' because it has an unlocked input ('{input}')"
        ));
        return;
    }
    let target = fr.dir.join("flake.lock");
    if let Err(e) = locker::write(&target, lock, fr.in_git()) {
        log::line(&format!(
            "warning: cannot write '{}': {e}; the lock stays in memory",
            target.display()
        ));
    }
}

/// The lock of the flake in `fr.dir`, computed from `old` without a write.
/// What it names is on this machine and on the network now, so the run is
/// not cached.
fn relock(ev: &mut Evaluator, fr: &FlakeRef, old: &[u8]) -> result::Result<Vec<u8>, String> {
    if !fr.in_place() {
        return Err("iets locks a flake only in a directory or a working tree".into());
    }
    // the locker reads and fetches outside the allow lists
    if ev.restrict_eval() {
        return Err("iets computes no lock in restricted mode".into());
    }
    ev.trace().mark_uncacheable();
    let opts = locker::Options {
        update: locker::Update::Nothing,
        unlocked_paths: false,
        base: fr.dir.clone(),
        registry: false,
    };
    let cfg = EvalConfig::new().pure(false);
    let locked =
        locker::Locker::new(cfg, &opts, Some(old)).and_then(|l| l.lock_flake(&fr.dir, Vec::new()));
    locked
        .map(|(text, _)| text.into_bytes())
        .map_err(|e| e.to_string())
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
        let root = scm_root(&p, scm, &s).map_err(|e| eval_error(e, pos))?;
        let root = store_hooks::local_dir(ev, &sys::path_to_internal(&root), pos)
            // Nix can fetch a locked source outside the native allow list.
            // Classic mode must delegate that case rather than reject it.
            .map_err(|mut e| {
                e.kind = ErrorKind::Unsupported;
                e
            })?;
        if !p.input.contains_key("rev") && ev.trace().is_on() {
            ev.trace()
                .stat_now(&sys::path_to_internal(&scm.root_marker(&root)), true);
        }
        let fr =
            scm_flake(&p, scm, &s, Vec::new(), root.clone()).map_err(|e| eval_error(e, pos))?;
        if let SourceRef::Tracked { root: real, .. } = &fr.source {
            ev.trace().canon(&sys::path_to_internal(&root), Some(real));
        }
        return load_flake(ev, &fr, false);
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
    load_flake_tree(ev, &fr, root, false, true)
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
    load_flake_tree(ev, &fr, root, false, true)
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
    let result = eval_flake_value(ev, fr)?;
    select_output(ev, fr, result)
}

/// `fr.attr` of the outputs in `result`, the value [`eval_flake_value`] gave.
pub fn select_output(ev: &mut Evaluator, fr: &FlakeRef, result: Word) -> EvalResult<Word> {
    let pos = Pos::NONE;
    let attrs = ev.force_attrs(result, pos, "while evaluating the flake")?;
    let outputs_sym = ev.sym(b"outputs");
    let Some(outputs) = attrs.get(outputs_sym) else {
        return Err(EvalError::boxed(
            ErrorKind::MissingAttr,
            format!("flake '{}' has no attribute 'outputs'", fr.dir.display()),
            pos,
        ));
    };
    let outputs = outputs.cell.get();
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
    if root.rev().is_none() {
        let submodules = source::bool_attr(&attrs, "submodules").unwrap_or(false);
        if submodules == source::bool_attr(&root.attrs, "submodules").unwrap_or(false) {
            return Ok(None);
        }
        let scm = source::scm::named("git").expect("Git source");
        return source::tracked_source(ev, scm, repo, &root.subdir, submodules, pos).map(Some);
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
    Ok(match original_of(&url, require_tree) {
        Ok(original) => Declared::Ref(url, original),
        // Nix refuses the url before it reads the lock
        Err(e @ Error::Flake(_)) => return Err(eval_error(e, Pos::NONE)),
        Err(_) => Declared::Unknown,
    })
}

/// The `original` a lock records for the flake reference `url`.
pub(crate) fn original_of(
    url: &str,
    require_tree: bool,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut p = flakeref::parse_with_tree(url, require_tree)?;
    if !p.dir.is_empty() {
        p.input
            .insert("dir".into(), AttrVal::Str(mem::take(&mut p.dir)));
    }
    Ok(p.input
        .into_iter()
        .map(|(k, v)| (k, attr_json(v)))
        .collect())
}

pub(crate) fn attr_json(v: AttrVal) -> serde_json::Value {
    match v {
        AttrVal::Str(s) => serde_json::Value::String(s),
        AttrVal::Bool(b) => serde_json::Value::Bool(b),
        AttrVal::Int(n) => serde_json::Value::from(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::internal_string;
    use std::fs;

    use crate::source::scm;
    use crate::store::nar::tests::{Tree, tree};
    use rstest::rstest;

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
}
