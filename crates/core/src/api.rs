//! The entry points a frontend needs: evaluation arguments, the evaluate
//! call, error reporting, the build target list and the cache key. The
//! `iets` command line is one frontend on top of this; docs/reference/library.md
//! lists the whole surface.

pub use crate::parallel::fiber::MAIN_STACK;

pub mod build;
pub mod drvshow;
pub mod fetch;
pub mod flake;
pub mod installable;
pub mod render;
pub mod run;
pub mod search;
pub mod shell;

#[cfg(test)]
mod concurrent_eval;
#[cfg(test)]
pub mod testkit;
pub mod value;
pub mod watch;

use crate::compile::cache::IrCache;
use crate::env::Env;
use crate::eval::{self, Error, ErrorKind, EvalConfig, Evaluator, Pos, search_path};
use crate::flake::{eval_flake_value, parse_flake_ref, select_output};
use crate::lint::{self, Level, Scope};
use crate::provenance::{describe_pos, rewrite_msg};
use crate::runtime::Word;
use crate::session::Session;
use crate::store::path::{StorePath, store_dir};
use crate::sys::{self, OsStringExt};
use crate::trace::key::{Key, has_relative_path};
use crate::trace::run::Cache;
use crate::{argv, compile, config, error, log, parallel, project};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::{env, fs};

/// Everything one evaluation needs. `EvalArgs::new()` holds the defaults;
/// `crate::cli::parse_eval_args` fills it from a command line.
#[derive(Clone)]
pub struct EvalArgs {
    pub strict: bool,
    pub json: bool,
    pub raw: bool,
    /// `--apply EXPR`: function applied to each evaluated value before printing.
    pub apply: Option<String>,
    pub includes: Vec<(Vec<u8>, Vec<u8>)>,
    pub args: Vec<(Vec<u8>, ArgKind)>,
    pub input: Option<Input>,
    /// Installables before `input`. Only `iets build` uses them.
    pub more: Vec<Input>,
    /// Destination in CLI argument encoding, like a file input.
    pub dump_drvs: Option<String>,
    pub attr: Option<String>,
    /// Every `-A` in order; `attr` is the last. Only `iets eval` reads them all.
    pub attrs: Vec<String>,
    /// `--lint SELECTOR=LEVEL` in order; applied after `iets.toml` and
    /// `IETS_LINT` (docs/reference/lints.md).
    pub lints: Vec<(String, Level)>,
    /// `--lint-root DIR`: lint roots after the entry directory.
    pub lint_roots: Vec<String>,
    /// `--lint-scope root|all`; `None` keeps `iets.toml`'s or the default.
    pub lint_scope: Option<Scope>,
    pub workers: usize,
    pub timings: bool,
    /// `--no-tracing-cache` or `IETS_CACHE=0`: evaluate, never replay a run.
    pub no_tracing_cache: bool,
    /// `--no-ir-cache` or `IETS_CACHE=0`: compile every import from source.
    pub no_ir_cache: bool,
    pub cache_dir: Option<String>,
    /// `eval-jobs --flake DIR` with no fragment: the whole `callFlake` result,
    /// not its `outputs`.
    pub flake_whole: bool,
    /// The last of `--pure-eval`, `--no-pure-eval`, `--impure` and `--option
    /// pure-eval`; `None` when none was given (docs/reference/settings.md).
    pub pure: Option<bool>,
    /// `--reference-lock-file PATH`: the root flake's lock file, in place of
    /// its own `flake.lock`. It must be complete all the same.
    pub reference_lock_file: Option<String>,
    /// Build what an import from derivation needs. Off in a library.
    pub builds: bool,
    /// `--builder`: where an import from derivation builds.
    pub builder: Option<String>,
    /// What the lint configuration reads: `IETS_LINT` and the config home.
    pub env: Env,
}

impl Default for EvalArgs {
    fn default() -> EvalArgs {
        let cache = Session::current().settings().cache;
        EvalArgs {
            strict: false,
            json: false,
            raw: false,
            apply: None,
            includes: Vec::new(),
            args: Vec::new(),
            input: None,
            more: Vec::new(),
            dump_drvs: None,
            attr: None,
            attrs: Vec::new(),
            lints: Vec::new(),
            lint_roots: Vec::new(),
            lint_scope: None,
            workers: parallel::default_workers(),
            timings: false,
            no_tracing_cache: !cache,
            no_ir_cache: !cache,
            cache_dir: None,
            flake_whole: false,
            pure: None,
            reference_lock_file: None,
            builds: false,
            builder: None,
            env: Session::current().env.clone(),
        }
    }
}

impl EvalArgs {
    pub fn new() -> EvalArgs {
        EvalArgs::default()
    }

    /// `base` plus what these arguments set: the lints, the IR cache, the
    /// search path, `--dump-drvs` and whether an import from derivation
    /// builds. `base` holds the system and `pure-eval`.
    /// `cache_dir` goes on `base`'s session.
    pub fn config(&self, base: EvalConfig) -> Result<EvalConfig, Box<Error>> {
        if let Some(d) = &self.cache_dir {
            base.configured_session().set_cache_dir(d);
        }
        let includes = includes_in(base.configured_session(), &self.includes);
        let base = base.lints(lint_config(self)?);
        let session = base.configured_session().clone();
        // nix.conf can turn `restrict-eval` on, but not off when the caller
        // already set it on `base`
        let base = match session.nix_conf.get() {
            Some(conf) if !base.is_restrict_eval() => base
                .restrict_eval(conf.restrict_eval())
                .allowed_uris(conf.allowed_uris()),
            _ => base,
        };
        let ir_cache = {
            let _entered = base.configured_session().enter();
            self.ir_cache()
        };
        let c = (base.ir_cache(ir_cache).search_path(includes))
            .builds(self.builds)
            .builder(self.builder.clone());
        let Some(dir) = &self.dump_drvs else {
            return Ok(c);
        };
        let dir = PathBuf::from(argv::os(dir));
        fs::create_dir_all(&dir).map_err(|e| {
            Error::boxed(
                ErrorKind::Io,
                format!("cannot create '{}': {e}", dir.display()),
                Pos::NONE,
            )
        })?;
        Ok(c.dump_dir(dir))
    }

    /// The compiled-file cache of `--no-ir-cache` and `--cache-dir`
    /// (docs/explanation/caching.md).
    pub fn ir_cache(&self) -> Option<Arc<IrCache>> {
        if self.no_ir_cache {
            return None;
        }
        IrCache::locate(self.cache_dir.as_deref(), self.timings).map(Arc::new)
    }
}

#[derive(Clone)]
pub enum ArgKind {
    Expr(String),
    Str(String),
}

#[derive(Clone)]
pub enum Input {
    Expr(String),
    File(String),
    /// `DIR#attr.path`, see `crate::api::flake`.
    Flake(String),
}

/// A `-I prefix=path` (or `-I path`) entry as a pair: the path absolute, a
/// URL as given.
pub fn parse_include(s: &str) -> (Vec<u8>, Vec<u8>) {
    let (prefix, path) = s.split_once('=').unwrap_or(("", s));
    let path = if search_path::is_url(path.as_bytes()) {
        argv::bytes(path)
    } else {
        abs_path(path, &cwd())
    };
    (argv::bytes(prefix), path)
}

/// The decoded name of a `<name>` file operand.
fn lookup_name(f: &str) -> Option<Vec<u8>> {
    let name = f.strip_prefix('<')?.strip_suffix('>')?;
    (!name.is_empty()).then(|| argv::bytes(name))
}

/// `lookupFileArg`: `<name>` is looked up in the search path.
pub fn lookup_file_arg(ev: &mut Evaluator, f: &str, cwd: &[u8]) -> eval::EvalResult<Vec<u8>> {
    if let Some(name) = lookup_name(f) {
        let entries = ev.search_path().to_vec();
        return ev.find_file(&entries, &name, Pos::NONE);
    }
    Ok(abs_path(f, cwd))
}

fn home() -> Option<Vec<u8>> {
    env::var_os("HOME").map(|h| sys::from_native(&h.into_vec()).into_owned())
}

pub fn flake_ref(f: &str, cwd: &[u8]) -> error::Result<flake::FlakeRef> {
    parse_flake_ref(f, cwd, home().as_deref())
}

/// An evaluation error as a value a host can render itself. Positions and
/// the store paths inside the messages name the local file the source was
/// copied from, when one is known (docs/explanation/provenance.md).
pub fn report_of(ev: &Evaluator, e: &Error) -> log::Report {
    let at = |pos: Pos| describe_pos(ev, pos).unwrap_or_else(|| ev.describe_pos(pos));
    ev.lints.flush();
    // a lint message resolves its own paths (lint::Evaluator::lint_shown_path)
    let msg = if e.kind == ErrorKind::Lint {
        e.msg.clone()
    } else {
        rewrite_msg(ev, &e.msg)
    };
    // input fetch errors open with "iets: " (source/remote.rs); after "error: " that only doubles
    let msg = msg.strip_prefix("iets: ").unwrap_or(&msg);
    let mut r = log::Report::eval(e, msg, &at, &|m| rewrite_msg(ev, m));
    if e.kind == ErrorKind::Lint {
        r.site = ev.lint_site_of_error(e);
    }
    r
}

/// The same report, sent to the session's log, with the exit code.
pub fn report(ev: &Evaluator, e: &Error) -> i32 {
    report_of(ev, e).emit()
}

/// The directory the `iets.toml` walk starts from: the entry file's
/// directory, the flake directory, or cwd for an expression or `<name>`.
pub fn entry_dir(a: &EvalArgs) -> PathBuf {
    let cwd = cwd();
    let bytes = match &a.input {
        Some(Input::File(f)) if lookup_name(f).is_none() => {
            eval::dir_of(&abs_path(f, &cwd)).to_vec()
        }
        Some(Input::Flake(f)) => match flake_ref(f, &cwd) {
            Ok(fr) => return fr.dir,
            Err(_) => cwd,
        },
        _ => cwd,
    };
    sys::path_from_internal(&bytes)
}

/// The project this run's sources belong to: the root `crate::project` finds
/// at or above [`entry_dir`], else that directory. A pure evaluation reads below
/// it. It is part of the tracing-cache key, so a marker that appears above the
/// entry asks for a new entry. A flake gets none: its root tree is already a
/// filtered store copy, and an unfiltered second root would let it read an
/// untracked file by its absolute path (docs/explanation/flakes-and-sources.md).
pub fn project_root(a: &EvalArgs) -> Option<Vec<u8>> {
    if matches!(a.input, Some(Input::Flake(_))) {
        return None;
    }
    let dir = entry_dir(a);
    let root = project::find(&dir).unwrap_or(dir);
    Some(sys::path_to_internal(&root))
}

/// The lint configuration of a run (docs/reference/lints.md).
pub fn lint_config(a: &EvalArgs) -> Result<lint::Config, Box<Error>> {
    let cwd = cwd();
    let roots: Vec<Vec<u8>> = a.lint_roots.iter().map(|r| abs_path(r, &cwd)).collect();
    lint::Config::resolve(Some(&entry_dir(a)), &a.lints, &roots, a.lint_scope, &a.env)
        .map_err(|m| Error::boxed(ErrorKind::Eval, m, Pos::NONE))
}

/// Evaluates the input, `--arg`s and `-A` included. The settings of `a` are
/// on `ev` already (`EvalArgs::config`).
pub fn evaluate(ev: &mut Evaluator, a: EvalArgs) -> Result<Word, Box<Error>> {
    evaluate_with(ev, a, &mut Loaded::default())
}

/// Flakes already loaded, so installables of one flake load it once. The
/// source is part of the match: `path:.` and a git-tracked `.` are two trees.
#[derive(Default)]
pub struct Loaded(Vec<(flake::FlakeRef, Word)>);

impl Loaded {
    fn get(&self, fr: &flake::FlakeRef) -> Option<Word> {
        let same = |o: &flake::FlakeRef| {
            o.dir == fr.dir && o.source == fr.source && o.lock == fr.lock && o.probed == fr.probed
        };
        self.0.iter().find(|(o, _)| same(o)).map(|(_, w)| *w)
    }
}

/// [`evaluate`] with the flake loads of earlier calls reused.
pub fn evaluate_with(
    ev: &mut Evaluator,
    a: EvalArgs,
    loaded: &mut Loaded,
) -> Result<Word, Box<Error>> {
    let (root, args) = input_and_args(ev, &a, loaded)?;
    select(ev, root, a.attr.as_deref(), args, !a.args.is_empty())
}

/// Visit each selected value in order, applying explicit auto arguments to
/// that value as in `nix-instantiate --eval`. The input and arguments are shared.
pub fn evaluate_each(
    ev: &mut Evaluator,
    a: &EvalArgs,
    mut each: impl FnMut(&mut Evaluator, Word) -> Result<(), Box<Error>>,
) -> Result<(), Box<Error>> {
    let (root, args) = input_and_args(ev, a, &mut Loaded::default())?;
    let mut emit = |path: &str| {
        let v = installable::find_along_attr_path(ev, root, path, args)?;
        let v = if a.args.is_empty() {
            v
        } else {
            ev.auto_call(v, args)?
        };
        each(ev, v)
    };
    if a.attrs.is_empty() {
        return emit(a.attr.as_deref().unwrap_or(""));
    }
    for attr in &a.attrs {
        emit(attr)?;
    }
    Ok(())
}

fn select(
    ev: &mut Evaluator,
    root: Word,
    attr: Option<&str>,
    args: Word,
    has_args: bool,
) -> Result<Word, Box<Error>> {
    match attr {
        Some(attr) => installable::find_along_attr_path(ev, root, attr, args),
        // nix-instantiate.cc: no attribute path, so the top level is called
        // only when there is something to call it with
        None if has_args => ev.auto_call(root, args),
        None => Ok(root),
    }
}

fn input_and_args(
    ev: &mut Evaluator,
    a: &EvalArgs,
    loaded: &mut Loaded,
) -> Result<(Word, Word), Box<Error>> {
    let cwd = cwd();

    let v = match &a.input {
        Some(Input::Expr(e)) => ev.eval_string(e, &cwd)?,
        Some(Input::File(f)) => {
            let p = lookup_file_arg(ev, f, &cwd)?;
            ev.eval_file(&p, Pos::NONE)?
        }
        Some(Input::Flake(f)) => {
            let mut fr = flake_ref(f, &cwd).map_err(|m| {
                let kind = match m {
                    error::Error::Unsupported(_) => ErrorKind::Unsupported,
                    _ => ErrorKind::Eval,
                };
                Error::boxed(kind, m.to_string(), Pos::NONE)
            })?;
            fr.lock = a
                .reference_lock_file
                .as_deref()
                .map(|p| abs_pathbuf(p, &cwd));
            let whole = match loaded.get(&fr) {
                Some(w) => w,
                None => {
                    let w = eval_flake_value(ev, &fr)?;
                    loaded.0.push((fr.clone(), w));
                    w
                }
            };
            if a.flake_whole && fr.attr.is_empty() {
                whole
            } else {
                select_output(ev, &fr, whole)?
            }
        }
        None => {
            return Err(Error::boxed(
                ErrorKind::Eval,
                "nothing to evaluate: no expression, file or flake",
                Pos::NONE,
            ));
        }
    };
    let args = auto_args(ev, &a.args, &cwd)?;
    Ok((v, args))
}

/// Like Nix's autoArgs.insert_or_assign, only the last binding of each name survives.
pub fn last_auto_args<N: AsRef<[u8]>>(args: &[(N, ArgKind)]) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut last: Vec<_> = (0..args.len())
        .rev()
        .filter(|&i| seen.insert(args[i].0.as_ref()))
        .collect();
    last.reverse();
    last
}

/// The `--arg`/`--argstr` attrset (`nix-instantiate`'s autoArgs).
pub fn auto_args<N: AsRef<[u8]>>(
    ev: &mut Evaluator,
    args: &[(N, ArgKind)],
    cwd: &[u8],
) -> Result<Word, Box<Error>> {
    auto_args_with(ev, args, cwd, last_auto_args(args), |_| Ok(None))
}

/// Evaluate selected arguments in order. An eval-jobs source supplies its
/// bytes when its turn arrives, just as an expression is parsed at its turn.
pub fn auto_args_with<N: AsRef<[u8]>>(
    ev: &mut Evaluator,
    args: &[(N, ArgKind)],
    cwd: &[u8],
    order: Vec<usize>,
    mut source: impl FnMut(usize) -> eval::EvalResult<Option<Vec<u8>>>,
) -> eval::EvalResult<Word> {
    let mut entries = Vec::with_capacity(order.len());
    for i in order {
        let (name, kind) = &args[i];
        let w = match (source(i)?, kind) {
            (Some(bytes), _) => ev.mk_string(&bytes),
            (None, ArgKind::Expr(e)) => {
                let ir = ev.compile_source(b"\xc2\xabarg\xc2\xbb", argv::bytes(e), cwd, None)?;
                let root = ev.root_env;
                ev.arena.mk_thunk(root, ir)
            }
            (None, ArgKind::Str(s)) => ev.mk_string(&argv::bytes(s)),
        };
        let sym = ev.sym(name.as_ref());
        entries.push((sym, Pos::NONE, w));
    }
    ev.mk_attrs(&mut entries, Pos::NONE)
}

pub fn cwd() -> Vec<u8> {
    env::current_dir()
        .map(|p| sys::path_to_internal(&p))
        .unwrap_or_else(|_| b"/".to_vec())
}

/// [`abs_path`] as a path.
pub fn abs_pathbuf(f: &str, cwd: &[u8]) -> PathBuf {
    sys::path_from_internal(&abs_path(f, cwd))
}

/// `f` is in `crate::argv`'s encoding.
pub fn abs_path(f: &str, cwd: &[u8]) -> Vec<u8> {
    let p = sys::from_native(&argv::bytes(f)).into_owned();
    if p.starts_with(b"/") {
        return p;
    }
    let mut full = cwd.to_vec();
    full.push(b'/');
    full.extend_from_slice(&p);
    compile::canon_path(&full)
}

/// `-I` entries first, then `NIX_PATH`, then the `nix-path` setting of the
/// nix.conf this run loaded, as `(prefix, path)` pairs. Nix's channel
/// defaults are not here.
pub fn full_includes(includes: &[(Vec<u8>, Vec<u8>)]) -> Vec<(Vec<u8>, Vec<u8>)> {
    includes_in(&Session::current(), includes)
}

fn includes_in(session: &Session, includes: &[(Vec<u8>, Vec<u8>)]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (replaces, setting) = session
        .nix_conf
        .get()
        .map_or((false, Vec::new()), |c| c.nix_path());
    let env = session.env.var("NIX_PATH").filter(|_| !replaces);
    let env = env
        .iter()
        .flat_map(|np| search_path::split(np))
        .filter(|s| !s.is_empty());
    let mut all = includes.to_vec();
    all.extend(
        env.chain(setting.iter().map(String::as_str))
            .map(parse_include),
    );
    all
}

/// The derivations to build and the outputs to print: `wanted` plus the
/// outputs the roots' string context named. For per-derivation output selections,
/// use [`build::root_outputs`].
pub fn build_targets(
    wanted: &[String],
    roots: &[(StorePath, Option<String>)],
) -> (Vec<StorePath>, Vec<String>) {
    let mut outputs = wanted.to_vec();
    for (_, out) in roots {
        if let Some(o) = out
            && !outputs.contains(o)
        {
            outputs.push(o.clone());
        }
    }
    (roots.iter().map(|(p, _)| p.clone()).collect(), outputs)
}

/// The tracing cache for this run, keyed on the eval arguments. `None` when the
/// cache is off or the command cannot be keyed.
pub fn setup_cache(a: &EvalArgs, subcommand: &str, cfg: &EvalConfig) -> Option<Cache> {
    setup_cache_more(a, subcommand, cfg, &[])
}

/// [`setup_cache`] for a command that takes several installables. `more` is
/// every one after `a.input`: further flake references, or further attribute
/// paths into the one `--expr` or `--file` value.
pub fn setup_cache_more(
    a: &EvalArgs,
    subcommand: &str,
    cfg: &EvalConfig,
    more: &[String],
) -> Option<Cache> {
    setup_cache_with(a, subcommand, cfg, more, false, |_| false)
}

/// [`setup_cache_more`] with `extra` hashing a subcommand's own fields into
/// the key. `extra` is true when one of them names a relative path, so the
/// key holds the working directory too. A run under `--dump-drvs` has no
/// cache, as a hit would write none of its files, unless `replays_dumps`:
/// the caller writes them from the entry's tables.
pub fn setup_cache_with(
    a: &EvalArgs,
    subcommand: &str,
    cfg: &EvalConfig,
    more: &[String],
    replays_dumps: bool,
    extra: impl FnOnce(&mut Key) -> bool,
) -> Option<Cache> {
    if a.no_tracing_cache || (a.dump_drvs.is_some() && !replays_dumps) {
        return None;
    }
    let key = cache_key(a, subcommand, cfg, more, extra)?;
    let _entered = cfg.configured_session().enter();
    Cache::open(a.cache_dir.as_deref(), key, a.timings)
}

fn cache_key(
    a: &EvalArgs,
    subcommand: &str,
    cfg: &EvalConfig,
    more: &[String],
    extra: impl FnOnce(&mut Key) -> bool,
) -> Option<Key> {
    // A manually constructed session may defer reading nix.conf until a
    // builtin needs it. Looking for a cache entry must preserve that choice.
    let conf = cfg.configured_session().nix_conf.get()?;
    let cwd = cwd();
    let mut k = Key::new(subcommand);
    // Every field is named here, so a new one does not compile until it is
    // placed: in the key below, or in this list of what cannot change a
    // result.
    let EvalArgs {
        strict: _,
        json: _,
        raw: _,
        apply: _,
        includes: _, // through `cfg.configured_search_path()`
        args: _,
        input: _,
        more: _,      // the caller passes them as `more`
        dump_drvs: _, // `setup_cache_with` decides
        attr: _,
        attrs: _,
        lints: _, // these three through `cfg.configured_lints()`
        lint_roots: _,
        lint_scope: _,
        workers: _,
        timings: _,
        no_tracing_cache: _,
        no_ir_cache: _,
        cache_dir: _,
        flake_whole: _, // on for `eval-jobs` alone, and the command is in the key
        pure: _,        // through `cfg.is_pure()`
        reference_lock_file: _,
        builds: _,  // through `cfg.is_building()`
        builder: _, // where a build runs, not what it gives
        env: _,     // the lint configuration, which is in the key
    } = a;
    // a run that may not build refuses an import whose output is missing
    if !cfg.is_building() {
        k.field("no-builds", b"");
    }
    if cfg.is_pure() {
        k.field("pure-eval", b"1");
        // the root the evaluator enforces, which an embedder may have set
        match cfg.configured_project_root() {
            Some(root) => k.field("project-root", root),
            None => k.field("no-project-root", b""),
        }
    }
    // the read set holds the file this names, but not the fact that another
    // run read another file under the same command
    if let Some(p) = &a.reference_lock_file {
        k.field("reference-lock-file", &abs_path(p, &cwd));
    }
    if cfg.is_restrict_eval() {
        k.field("restrict-eval", b"1");
        for uri in cfg.configured_allowed_uris() {
            k.field("allowed-uri", uri.as_bytes());
        }
        // the roots have symlinks resolved, so a retargeted link changes them
        for root in cfg.allowed_roots() {
            k.field("restricted-root", root);
        }
    }
    let mut needs_cwd = false;
    match a.input.as_ref()? {
        Input::Expr(e) => {
            k.field("expr", e.as_bytes());
            needs_cwd |= has_relative_path(e);
        }
        // The file and the flake are named by path, never by content: the run
        // reads them through the traced reader, so the read set holds them,
        // and editing one invalidates the entry it belongs to instead of
        // asking a new key. One command keeps one entry, and an edit says
        // what changed.
        Input::File(f) => {
            k.field("file", &abs_path(f, &cwd));
        }
        Input::Flake(f) => {
            let fr = flake_ref(f, &cwd).ok()?;
            k.field("flake", f.as_bytes());
            k.field("flake-dir", fr.dir.as_os_str().as_encoded_bytes());
            needs_cwd = true;
        }
    }
    for m in more {
        if matches!(a.input, Some(Input::Flake(_))) {
            let fr = flake_ref(m, &cwd).ok()?;
            k.field("flake", m.as_bytes());
            k.field("flake-dir", fr.dir.as_os_str().as_encoded_bytes());
        } else {
            k.field("more-attr", m.as_bytes());
        }
    }
    for (name, kind) in &a.args {
        match kind {
            ArgKind::Expr(e) => {
                k.field("arg", name);
                k.field("val", e.as_bytes());
                needs_cwd = needs_cwd || has_relative_path(e);
            }
            ArgKind::Str(s) => {
                k.field("argstr", name);
                k.field("val", s.as_bytes());
            }
        }
    }
    for (prefix, path) in cfg.configured_search_path() {
        k.field("include-prefix", prefix);
        k.field("include-path", path);
    }
    if a.attrs.is_empty() {
        if let Some(attr) = &a.attr {
            k.field("attr", attr.as_bytes());
        }
    } else {
        for attr in &a.attrs {
            k.field("attr", attr.as_bytes());
        }
    }
    k.flag("strict", a.strict);
    k.flag("json", a.json);
    k.flag("raw", a.raw);
    if let Some(apply) = &a.apply {
        k.field("apply", apply.as_bytes());
        needs_cwd |= has_relative_path(apply);
    }
    cfg.configured_lints().add_to_key(&mut k);
    k.field("system", cfg.current_system().as_bytes());
    k.field("store-dir", store_dir().as_bytes());
    // what builtins.fetchClosure trusts
    k.field(
        "trusted-public-keys",
        conf.trusted_public_keys().join(" ").as_bytes(),
    );
    k.field(
        "require-sigs",
        conf.str("require-sigs").unwrap_or("").as_bytes(),
    );
    // a non-default setting fails or warns where the default builds silently
    if config::import_from_derivation(cfg.configured_session()) != (true, false) {
        k.field("built-outputs", b"0");
    }
    needs_cwd |= extra(&mut k);
    if needs_cwd {
        k.field("cwd", &cwd);
    }
    Some(k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured_session() -> Arc<Session> {
        let s = Session::new();
        s.nix_conf.set(config::Config::empty()).unwrap();
        s
    }

    #[test]
    fn the_search_path_uses_the_configured_session() {
        let ambient = Session::with_env(Env::isolated().with([("NIX_PATH", "x=/ambient")]));
        let _entered = ambient.enter();
        let owner = Session::with_env(Env::isolated().with([("NIX_PATH", "x=/owner")]));
        let mut args = EvalArgs::new();
        args.no_ir_cache = true;
        let cfg = args.config(EvalConfig::new().session(owner)).unwrap();
        assert_eq!(cfg.configured_search_path(), &[parse_include("x=/owner")]);
    }

    #[test]
    fn entry_dir_of_a_lookup_operand_is_the_working_directory() {
        let mut a = EvalArgs::new();
        a.input = Some(Input::File("<src/default.nix>".into()));
        assert_eq!(entry_dir(&a), sys::path_from_internal(&cwd()));
        a.input = Some(Input::File("/dir/default.nix".into()));
        assert_eq!(entry_dir(&a), sys::path_from_internal(b"/dir"));
    }

    #[test]
    fn a_lookup_name_keeps_bytes_that_are_not_utf8() {
        let operand = argv::encode_bytes(b"<src/\xff.nix>");
        assert_eq!(lookup_name(&operand).unwrap(), b"src/\xff.nix");
        assert_eq!(lookup_name("<>"), None);
        assert_eq!(lookup_name("src/default.nix"), None);
    }

    #[test]
    fn the_cache_key_uses_the_configured_ifd_policy() {
        let mut a = EvalArgs::new();
        a.input = Some(Input::Expr("1".into()));
        let key = |allow| {
            let session = Session::new();
            let mut conf = config::Config::empty();
            conf.set("allow-import-from-derivation", allow);
            session.nix_conf.set(conf).unwrap();
            let cfg = EvalConfig::new().session(session);
            cache_key(&a, "eval", &cfg, &[], |_| false)
                .unwrap()
                .finish()
        };
        assert_ne!(key("true"), key("false"));
    }

    #[test]
    fn nix_conf_cannot_turn_off_restrict_eval_set_by_the_caller() {
        let restricted = |caller: bool, conf: Option<&str>| {
            let session = Session::new();
            let mut c = config::Config::empty();
            if let Some(v) = conf {
                c.set("restrict-eval", v);
            }
            session.nix_conf.set(c).unwrap();
            let mut args = EvalArgs::new();
            args.no_ir_cache = true;
            let base = EvalConfig::new().session(session).restrict_eval(caller);
            args.config(base).unwrap().is_restrict_eval()
        };
        assert!(restricted(true, None));
        assert!(restricted(true, Some("false")));
        assert!(restricted(false, Some("true")));
        assert!(!restricted(false, None));
    }

    #[test]
    fn the_cache_key_holds_the_enforced_project_root() {
        let _entered = configured_session().enter();
        let mut a = EvalArgs::new();
        a.input = Some(Input::Expr("1".into()));
        let key = |root: Option<&[u8]>| {
            let cfg = EvalConfig::new()
                .pure(true)
                .project_root(root.map(<[u8]>::to_vec));
            cache_key(&a, "eval", &cfg, &[], |_| false)
                .unwrap()
                .finish()
        };
        let none = key(None);
        assert_ne!(key(Some(b"/a")), key(Some(b"/b")));
        assert_ne!(key(Some(b"/a")), none);
    }

    #[test]
    fn the_cache_key_uses_the_configured_search_path_and_lints() {
        let _entered = configured_session().enter();
        let mut a = EvalArgs::new();
        a.input = Some(Input::Expr("1".into()));
        let key = |cfg| {
            cache_key(&a, "eval", &cfg, &[], |_| false)
                .unwrap()
                .finish()
        };
        let off = EvalConfig::new().lints(lint::Config::off());
        let baseline = key(off.clone());
        assert_ne!(
            baseline,
            key(off.search_path(vec![(b"x".to_vec(), b"/one".to_vec())]))
        );
        assert_ne!(baseline, key(EvalConfig::new()));
    }

    /// A URL stays as given; `<name>` on it is unsupported, so a classic
    /// command falls back to Nix, which fetches it.
    #[test]
    fn a_url_in_the_search_path_is_kept_and_unsupported() {
        let (prefix, path) = parse_include("nixpkgs=flake:nixpkgs");
        assert_eq!(
            (prefix.as_slice(), path.as_slice()),
            (b"nixpkgs".as_slice(), b"flake:nixpkgs".as_slice())
        );
        let (_, path) = parse_include("channel:nixos-unstable");
        assert_eq!(path, b"channel:nixos-unstable");
        assert!(parse_include("x").1.starts_with(b"/"));

        let mut a = EvalArgs::new();
        a.input = Some(Input::Expr("<nixpkgs>".into()));
        a.includes = vec![parse_include("nixpkgs=flake:nixpkgs")];
        a.pure = Some(false);
        let (_, rc, log) = testkit::eval(a);
        assert_ne!(rc, 0);
        assert!(log.contains("'flake:nixpkgs' is a URL"), "{log}");
    }
}
