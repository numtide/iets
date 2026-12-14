//! `nix` (src/nix): the subcommands iets implements — `eval`, `build`,
//! `derivation show`, `print-dev-env`, `develop`, `search`, `fmt`, `run` and
//! `flake prefetch-inputs` — with the same exec fallback as the rest of
//! classic mode for everything else.
//! See `docs/reference/classic.md`.

use std::iter;
use std::path::{PathBuf, is_separator};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use super::{
    Argv, Common, building, check_file, common_flag, develop, drvshow, eval_config, fallback, fmt,
    local, lookup_file_arg, run, settings, shell_settings, store_given,
};
use crate::api::build::{self, Dispatch, Root};
use crate::api::{self, flake, installable};
use crate::build::render::Style;
use crate::cli::{
    self, EvalArgs, Input, Outcome, Run, auto_args, cwd, devenv, render, report, search,
};
use crate::eval::{Error, ErrorKind, EvalConfig, EvalResult, Evaluator, FlakeLock, Pos};
use crate::provenance::Provenance;
use crate::remote::plan::Plan;
use crate::remote::worker::{Options, Transport};
use crate::runtime::Word;
use crate::store::path::{StorePath, store_dir};
use crate::{argv, config, error, ignored, log, print, session, sys};

const NAME: &str = "nix";
/// filetransfer.hh: the default of `http-connections`.
const HTTP_CONNECTIONS: usize = 25;

/// The flags accepted before the subcommand beside the settings
/// (`config::flag`), and how many values each takes. `global_flag` applies
/// them; `find_sub` only needs the arity.
const GLOBALS: &[(&str, usize)] = &[
    ("--impure", 0),
    ("--log-format", 1),
    ("--option", 2),
    ("-I", 1),
    ("--include", 1),
    ("--arg", 2),
    ("--argstr", 2),
    // The `nix-farm` wrapper passes `--eval-store auto` because the farm
    // refuses the worker-protocol tunnel; iets always evaluates locally.
    ("--eval-store", 1),
    ("-j", 1),
    // nixos-rebuild passes these to `nix build`.
    ("--verbose", 0),
    ("-v", 0),
    ("--quiet", 0),
    ("-k", 0),
];

pub(crate) fn global_arity(s: &str) -> Option<usize> {
    let listed = GLOBALS.iter().find(|(f, _)| *f == s).map(|(_, n)| *n);
    listed.or_else(|| config::flag(s).map(|(_, v)| usize::from(v.is_none())))
}

#[derive(Default)]
pub(super) struct Nix {
    pub c: Common,
    json: bool,
    raw: bool,
    pub expr: Option<String>,
    pub file: Option<String>,
    pub installables: Vec<String>,
    /// The `-o`/`--out-link` prefix; `--no-link` clears it.
    out_link: String,
    no_link: bool,
    print_out_paths: bool,
    print_build_logs: bool,
    /// `derivation show -r`.
    pub recursive: bool,
    /// `--pretty`/`--no-pretty`; `None` leaves the terminal default.
    pub pretty: Option<bool>,
    no_update_lock_file: bool,
    no_write_lock_file: bool,
}

/// Runs `nix <subcommand>`. `argv` is everything after `argv[0]`.
pub fn main(argv: &[String]) -> i32 {
    let k = match find_sub(argv) {
        Ok(k) => k,
        Err(reason) => fallback(NAME, argv, &reason),
    };
    let mut rest = argv.to_vec();
    let sub = rest.remove(k);
    match sub.as_str() {
        "eval" => eval_main(argv, &rest),
        "build" => build_main(argv, &rest),
        "print-dev-env" => dev_env_main(argv, &rest),
        "develop" => develop::main(argv, &rest),
        "fmt" => fmt::main(argv, &rest),
        "run" => run::main(argv, &rest),
        "search" => search::classic_main(argv, &rest),
        "derivation" if rest.get(k).is_some_and(|s| s == "show") => {
            rest.remove(k);
            drvshow::main(argv, &rest)
        }
        "flake" if rest.get(k).is_some_and(|s| s == "prefetch-inputs") => {
            rest.remove(k);
            prefetch_inputs_main(argv, &rest)
        }
        "flake" if rest.get(k).is_some_and(|s| s == "lock" || s == "update") => {
            let update = rest.remove(k) == "update";
            flake_lock_main(argv, &rest, update)
        }
        s => fallback(NAME, argv, &format!("subcommand '{s}'")),
    }
}

/// The index of the subcommand word: the first argument that is not one of
/// the global flags iets accepts.
fn find_sub(argv: &[String]) -> Result<usize, String> {
    let mut i = 0;
    while i < argv.len() {
        let s = &argv[i];
        if !s.starts_with('-') {
            return Ok(i);
        }
        let Some(arity) = global_arity(s) else {
            return Err(format!("'{s}' is not implemented"));
        };
        i += 1 + arity;
    }
    Err("no subcommand".into())
}

/// `Ok(true)`: consumed. `Ok(false)`: not one of ours. `Err`: fall back.
pub fn global_flag(c: &mut Common, a: &mut Argv, s: &str) -> Result<bool, String> {
    // eval_flag handles help in native mode and leaves it to Nix in classic mode.
    if !matches!(s, "-h" | "--help") && global_arity(s).is_none() {
        return Ok(false);
    }
    match s {
        "--accept-flake-config" => ignored::flag_for_nix_config(s),
        "--eval-store" => match a.value(s)?.as_str() {
            "auto" | "daemon" | "" => {
                ignored::flag(s, "iets evaluates in memory and needs no evaluation store")
            }
            v => return Err(format!("'--eval-store {v}' is not implemented")),
        },
        _ => return common_flag(c, a, s),
    }
    Ok(true)
}

fn parse_eval(argv: &[String]) -> Result<Nix, String> {
    let mut n = Nix::default();
    n.parse(argv, |n, _, s| {
        match s {
            "--json" => n.json = true,
            "--raw" => n.raw = true,
            // build logs are always shown
            "-L" | "--print-build-logs" => {}
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if n.raw && n.json {
        return Err("--raw and --json are mutually exclusive".into());
    }
    if n.installables.len() > 1 {
        return Err("'nix eval' takes one installable".into());
    }
    n.check_args_with_flake()?;
    Ok(n)
}

fn parse_build(argv: &[String]) -> Result<Nix, String> {
    let mut n = Nix {
        out_link: "result".into(),
        ..Nix::default()
    };
    n.parse(argv, |n, a, s| {
        match s {
            "-o" | "--out-link" => n.out_link = a.value(s)?,
            "--no-link" => n.no_link = true,
            "--print-out-paths" => n.print_out_paths = true,
            "-L" | "--print-build-logs" => n.print_build_logs = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if n.installables.is_empty() {
        n.installables.push(".".into());
    }
    n.check_args_with_flake()?;
    Ok(n)
}

impl Nix {
    /// The command line of a subcommand that takes installables. `own` gets
    /// each argument first and says whether it was one of its flags.
    pub(super) fn parse(
        &mut self,
        argv: &[String],
        mut own: impl FnMut(&mut Nix, &mut Argv, &str) -> Result<bool, String>,
    ) -> Result<(), String> {
        let mut a = Argv { all: argv, i: 0 };
        while a.i < argv.len() {
            let s = argv[a.i].clone();
            // args.cc:Args::parse: what follows the first `--` is positional
            if s == "--" {
                self.installables.extend_from_slice(&argv[a.i + 1..]);
                break;
            }
            if !own(self, &mut a, &s)? {
                match s.as_str() {
                    "--expr" => self.expr = Some(a.value(&s)?),
                    "-f" | "--file" => self.file = Some(a.value(&s)?),
                    "--no-write-lock-file" => self.no_write_lock_file = true,
                    "--no-update-lock-file" => self.no_update_lock_file = true,
                    _ if global_flag(&mut self.c, &mut a, &s)? => {}
                    _ if s.starts_with('-') => return Err(format!("'{s}' is not implemented")),
                    _ => self.installables.push(s),
                }
            }
            a.i += 1;
        }
        if self.expr.is_some() && self.file.is_some() {
            return Err("'--file' and '--expr' are exclusive".into());
        }
        check_file(self.file.as_deref())
    }

    /// installable-flake.cc: a flake installable refuses `--arg`/`--argstr`, so
    /// the real nix reports that better than iets would.
    pub(super) fn check_args_with_flake(&self) -> Result<(), String> {
        if !self.c.flags.args.is_empty() && self.expr.is_none() && self.file.is_none() {
            return Err("'--arg' and '--argstr' are incompatible with flakes".into());
        }
        Ok(())
    }

    /// `ec` as one run of `subcommand` with its tracing cache. The key is
    /// what changes the answer: the installables, `--expr` or `--file`, the
    /// `--arg`s, the search path, `pure-eval`, `--json` and `--raw`
    /// (`api::setup_cache_more` adds the system and the working directory).
    /// `strict` and `json` are the key fields a command without them is free
    /// to use. No other flag the parsers accept reaches the evaluator.
    pub(super) fn run(&self, ec: EvalConfig, subcommand: &str, strict: bool, json: bool) -> Run {
        let mut a = EvalArgs::new();
        let (first, more) = match self.installables.split_first() {
            Some((f, m)) => (f.clone(), m),
            None => (".".to_string(), &[][..]),
        };
        a.input = Some(match (&self.expr, &self.file) {
            (Some(e), _) => Input::Expr(e.clone()),
            (_, Some(f)) => Input::File(f.clone()),
            _ => Input::Flake(first.clone()),
        });
        if self.expr.is_some() || self.file.is_some() {
            a.attr = Some(first);
        }
        a.args = self.c.flags.args.clone();
        a.pure = self.c.flags.pure;
        a.no_update_lock_file = self.no_update_lock_file;
        a.no_write_lock_file = self.no_write_lock_file;
        a.strict = strict;
        a.json = json;
        a.raw = self.raw;
        Run::on(ec).cached_more(&a, subcommand, more)
    }
}

/// `settings` (`shell_settings` without `builder`) plus the `nix` command's
/// `pure-eval`. main.cc: pure unless a flag says otherwise; nix.conf's
/// setting does not change that, it only counts as set. installables.cc:
/// `--file` is impure, and refuses a `pure-eval` set anywhere.
pub fn nix_settings(
    c: &mut Common,
    file: bool,
    builder: bool,
) -> Result<(config::Config, Transport, Options), String> {
    let s = if builder {
        settings(c)
    } else {
        shell_settings(c)
    }?;
    let set = c.flags.pure.is_some() || s.0.overridden("pure-eval");
    let pure = c.flags.pure.unwrap_or(true);
    if file && pure && set {
        return Err("'--file' is not compatible with '--pure-eval'".into());
    }
    c.flags.pure = Some(pure && !file);
    Ok(s)
}

fn eval_main(argv: &[String], rest: &[String]) -> i32 {
    let mut n = match parse_eval(rest) {
        Ok(n) => n,
        Err(reason) => fallback(NAME, argv, &reason),
    };
    let (cfg, transport, options) = match nix_settings(&mut n.c, n.file.is_some(), true) {
        Ok(t) => t,
        Err(reason) => fallback(NAME, argv, &reason),
    };
    let ec = building(eval_config(&n.c, &cfg), &transport, &options);
    let run = n.run(ec, "nix eval", false, n.json);
    print_cached(argv, run, move |ev| eval_run(ev, &n))
}

/// Prints the stdout `f` makes, from the tracing cache when `run` hits it.
pub(super) fn print_cached(
    argv: &[String],
    run: Run,
    f: impl FnOnce(&mut Evaluator) -> error::Result<Vec<u8>> + Send + 'static,
) -> i32 {
    if let Some(text) = run.hit_result() {
        render::bytes(&text);
        return 0;
    }
    match cli::run_reported(run, move |ev, cache| {
        let text = f(ev)?;
        if let Some(c) = cache {
            c.write(ev, &text, false);
        }
        Ok(text)
    }) {
        Outcome::Failed(code) => code,
        Outcome::Unsupported(reason) => fallback(NAME, argv, &reason),
        Outcome::Ok(text) => {
            render::bytes(&text);
            0
        }
    }
}

/// `nix eval`: the whole stdout, already formatted.
fn eval_run(ev: &mut Evaluator, n: &Nix) -> error::Result<Vec<u8>> {
    let cwd = cwd();
    let mut out: Vec<u8> = Vec::new();
    let what = n.installables.first().map_or(".", String::as_str);
    let v = resolve(ev, n, what, &cwd)?;
    // installables.cc: the installable's value is forced before printing,
    // so an error at the top level is reported instead of printed.
    let v = ev.force(v)?;
    if n.raw {
        let mut ctx = Vec::new();
        let s = ev.coerce_to_string(
            v,
            &mut ctx,
            Pos::NONE,
            "while generating the eval command output",
            false,
            true,
            true,
        )?;
        out.extend_from_slice(&s);
    } else if n.json {
        let mut ctx = Vec::new();
        print::print_json(ev, v, &mut out, &mut ctx, true, Pos::NONE)?;
        out.push(b'\n');
    } else {
        print::print_eval(ev, v, &mut out)?;
        out.push(b'\n');
    }
    Ok(out)
}

fn build_main(argv: &[String], rest: &[String]) -> i32 {
    let mut n = match parse_build(rest) {
        Ok(n) => n,
        Err(reason) => fallback(NAME, argv, &reason),
    };
    let (cfg, transport, options) = match nix_settings(&mut n.c, n.file.is_some(), true) {
        Ok(t) => t,
        Err(reason) => fallback(NAME, argv, &reason),
    };
    let ec = building(eval_config(&n.c, &cfg), &transport, &options);
    let run = n.run(ec, "nix build", false, false);
    // a hit skips the evaluation and nothing else: the upload, the build,
    // the out-links and the roots all happen in `realise`
    if let Some((roots, plan)) = run.hit_plan() {
        return realise(&n, &transport, &options, &remembered(roots), plan);
    }
    let n = Arc::new(n);
    let m = Arc::clone(&n);
    match cli::run_reported(run, move |ev, cache| {
        let r = build_run(ev, &m)?;
        if let Some(c) = cache {
            c.write_build(ev, &remember(&r.0));
        }
        Ok(r)
    }) {
        Outcome::Failed(code) => code,
        Outcome::Unsupported(reason) => fallback(NAME, argv, &reason),
        Outcome::Ok((targets, plan)) => realise(&n, &transport, &options, &targets, *plan),
    }
}

/// `nix build`: what to build, and the closure to upload.
fn build_run(ev: &mut Evaluator, n: &Nix) -> error::Result<(Vec<installable::Install>, Box<Plan>)> {
    let cwd = cwd();
    let mut targets: Vec<installable::Install> = Vec::new();
    for what in &n.installables {
        let v = resolve(ev, n, what, &cwd)?;
        targets.push(installable::to_install(
            ev,
            v,
            what,
            n.expr.is_none() && n.file.is_none(),
        )?);
    }
    let roots = flat_roots(&targets);
    let plan = build::plan(ev, &Root::paths(&roots))?;
    Ok((targets, Box::new(plan)))
}

/// flake-prefetch-inputs.cc: every locked input the lock reaches, resolved in
/// parallel the way an evaluation resolves it (`source::tree`), on as many
/// threads as `http-connections`' default. A lock that is missing or
/// incomplete needs locking, which the real nix does.
fn prefetch_inputs_main(argv: &[String], rest: &[String]) -> i32 {
    let mut c = Common::default();
    let mut refs = Vec::new();
    let mut a = Argv { all: rest, i: 0 };
    while a.i < rest.len() {
        let s = rest[a.i].clone();
        match global_flag(&mut c, &mut a, &s) {
            Ok(true) => {}
            Ok(false) if !s.starts_with('-') => refs.push(s),
            Ok(false) => fallback(NAME, argv, &format!("'{s}' is not implemented")),
            Err(why) => fallback(NAME, argv, &why),
        }
        a.i += 1;
    }
    if refs.len() > 1 {
        fallback(NAME, argv, "'nix flake prefetch-inputs' takes one flake");
    }
    let fr = api::flake_ref(refs.first().map_or(".", String::as_str), &cwd())
        .unwrap_or_else(|e| fallback(NAME, argv, &e.to_string()));
    let todo = flake::info(&fr)
        .and_then(|i| i.inputs())
        .unwrap_or_else(|e| fallback(NAME, argv, &e.to_string()));
    let system = config::Config::load(&c.flags.overrides)
        .unwrap_or_else(|e| fallback(NAME, argv, &e.to_string()))
        .system();
    // `--impure` lets an input come from anywhere on this machine
    // (docs/explanation/pure-eval-and-local-sources.md)
    let pure = c.flags.pure.unwrap_or(true);
    let threads = todo.len().min(HTTP_CONNECTIONS);
    let queue = Mutex::new(todo.into_iter());
    let failed = AtomicBool::new(false);
    thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(session::bind(|| {
                for (name, r) in iter::from_fn(|| queue.lock().unwrap().next()) {
                    let mut ev = EvalConfig::new().system(&system).pure(pure).build();
                    if let Some(h) = r.nar_hash() {
                        ev.input_names.insert(h.to_string(), name);
                    }
                    if let Err(e) = flake::tree(&mut ev, &r) {
                        report(&ev, &e);
                        failed.store(true, Ordering::Relaxed);
                    }
                }
            }));
        }
    });
    i32::from(failed.into_inner())
}

fn parse_dev_env(argv: &[String]) -> Result<Nix, String> {
    let mut n = Nix::default();
    n.parse(argv, |n, _, s| {
        if s != "--json" {
            return Ok(false);
        }
        n.json = true;
        Ok(true)
    })?;
    if n.expr.is_some() || n.file.is_some() {
        return Err("'nix print-dev-env' with '--expr' or '--file' is not implemented".into());
    }
    if n.installables.len() > 1 {
        return Err("'nix print-dev-env' takes one installable".into());
    }
    n.check_args_with_flake()?;
    if let Some(what) = n.installables.first() {
        check_flake_installable(what)?;
    }
    Ok(n)
}

/// Store paths and output selections need Nix's installable parser. An
/// explicit `path:` reference can still name a flake inside the store.
pub(super) fn check_flake_installable(what: &str) -> Result<(), String> {
    if what.contains('^') {
        return Err(format!("the installable '{what}' selects outputs"));
    }
    // Nix only tries a store path for an installable with a slash.
    // A local link named `nixpkgs` must not shadow the registry ID.
    if !what.contains(is_separator) {
        return Ok(());
    }
    let path = PathBuf::from(argv::os(what));
    let bare = !what.contains(['#', '?']) && (path.is_absolute() || !flake::has_scheme(what));
    if path.starts_with(store_dir())
        || (bare && sys::fs::canonicalize(&path).is_ok_and(|p| p.starts_with(store_dir())))
    {
        return Err(format!("the installable '{what}' is a store path"));
    }
    Ok(())
}

/// `nix flake lock` and `nix flake update`: the lock of a local flake,
/// written beside its `flake.nix` or to `--output-lock-file`. `update`
/// takes input names and locks them again; without a name, all of them.
fn flake_lock_main(argv: &[String], rest: &[String], update: bool) -> i32 {
    let mut c = Common::default();
    let (mut refs, mut names, mut overrides) = (Vec::new(), Vec::new(), Vec::new());
    let (mut out, mut write) = (None, true);
    let mut a = Argv { all: rest, i: 0 };
    let next = |a: &mut Argv, flag: &str| {
        a.i += 1;
        let v = rest.get(a.i).cloned();
        v.unwrap_or_else(|| fallback(NAME, argv, &format!("'{flag}' needs an argument")))
    };
    while a.i < rest.len() {
        let s = rest[a.i].clone();
        match s.as_str() {
            "--output-lock-file" => out = Some(next(&mut a, &s)),
            "--no-write-lock-file" => write = false,
            "--override-input" => {
                let name = next(&mut a, &s);
                overrides.push((name, next(&mut a, &s)));
            }
            "--update-input" => names.push(next(&mut a, &s)),
            "--flake" if update => refs.push(next(&mut a, &s)),
            _ => match global_flag(&mut c, &mut a, &s) {
                Ok(true) => {}
                Ok(false) if !s.starts_with('-') && update => names.push(s),
                Ok(false) if !s.starts_with('-') => refs.push(s),
                Ok(false) => fallback(NAME, argv, &format!("'{s}' is not implemented")),
                Err(why) => fallback(NAME, argv, &why),
            },
        }
        a.i += 1;
    }
    if refs.len() > 1 {
        fallback(NAME, argv, "'nix flake lock' takes one flake");
    }
    let fr = api::flake_ref(refs.first().map_or(".", String::as_str), &cwd())
        .unwrap_or_else(|e| fallback(NAME, argv, &e.to_string()));
    if !fr.in_place() {
        fallback(
            NAME,
            argv,
            "iets locks a flake only in a directory or a working tree",
        );
    }
    let conf = config::Config::load(&c.flags.overrides)
        .unwrap_or_else(|e| fallback(NAME, argv, &e.to_string()));
    // the locker reads and fetches outside the allow lists
    if conf.restrict_eval() {
        fallback(NAME, argv, "iets computes no lock in restricted mode");
    }
    let system = conf.system();
    let which = match (update, names.is_empty()) {
        (true, true) => api::lock::Update::All,
        (_, false) => api::lock::Update::Only(names),
        (false, true) => api::lock::Update::Nothing,
    };
    // a lock names what is on this machine and on the network now
    let cfg = EvalConfig::new().system(&system).pure(false);
    let locked = match api::lock::lock_flake(cfg, &fr.dir, &overrides, which) {
        Ok(l) => l,
        Err(e) if e.kind == ErrorKind::Unsupported => fallback(NAME, argv, &e.msg),
        Err(e) => {
            log::line(&format!("error: {}", e.msg));
            return 1;
        }
    };
    if !write {
        return 0;
    }
    let (target, in_git) = match out {
        Some(path) => (PathBuf::from(path), false),
        None => (fr.dir.join("flake.lock"), fr.in_git()),
    };
    if let Err(e) = api::lock::write(&target, &locked.bytes, in_git) {
        log::line(&format!("error: cannot write '{}': {e}", target.display()));
        return 1;
    }
    0
}

/// `nix print-dev-env`: `iets print-dev-env` on the classic settings. The
/// environment runs here, so it takes `store` and not `builder`, as `nix
/// develop` does.
fn dev_env_main(argv: &[String], rest: &[String]) -> i32 {
    let mut n = match parse_dev_env(rest) {
        Ok(n) => n,
        Err(reason) => fallback(NAME, argv, &reason),
    };
    let (cfg, transport, options) = match nix_settings(&mut n.c, false, false) {
        Ok(t) => t,
        Err(reason) => fallback(NAME, argv, &reason),
    };
    if matches!(transport, Transport::Grpc(_)) {
        fallback(
            NAME,
            argv,
            "print-dev-env needs a Nix daemon; grpc:// only builds",
        );
    }
    let ec = building(eval_config(&n.c, &cfg), &transport, &options);
    let mut a = EvalArgs::new();
    a.includes = n.c.flags.includes.clone();
    a.pure = n.c.flags.pure;
    a.json = n.json;
    a.no_update_lock_file = n.no_update_lock_file;
    a.no_write_lock_file = n.no_write_lock_file;
    let installable = n.installables.pop().unwrap_or_else(|| ".".into());
    a.input = Some(Input::Flake(installable));
    match devenv::classic_print_dev_env(ec, a, transport, options) {
        Outcome::Ok(()) => 0,
        Outcome::Failed(code) => code,
        Outcome::Unsupported(reason) => fallback(NAME, argv, &reason),
    }
}

/// The value one installable names: an attribute of the `--expr`/`--file`
/// value, or a flake output attribute.
pub(super) fn resolve(ev: &mut Evaluator, n: &Nix, what: &str, cwd: &[u8]) -> EvalResult<Word> {
    let args = auto_args(ev, &n.c.flags.args, cwd)?;
    Ok(find(ev, n, what, cwd, args, installable::Prefixes::Package)?.value)
}

/// `nix run`: the program of the one installable, and the closure to upload.
/// installable-value.cc:getCursors auto-calls an `--expr`/`--file` value;
/// a flake output is taken as it is. The sources the program is in go to the
/// local store here, where it runs. The last part lists the store paths
/// needed on a cache hit when all outputs are known before the build.
pub(super) fn program(
    ev: &mut Evaluator,
    n: &Nix,
    options: &Options,
) -> error::Result<(installable::Program, Box<Plan>, Option<Vec<String>>)> {
    let cwd = cwd();
    let what = n.installables.first().map_or(".", String::as_str);
    // Attribute selection and the final call share the same --arg thunks.
    let args = auto_args(ev, &n.c.flags.args, &cwd)?;
    let mut found = find(ev, n, what, &cwd, args, installable::Prefixes::App)?;
    if n.expr.is_some() || n.file.is_some() {
        found.value = ev.auto_call(found.value, args)?;
    }
    let p = installable::to_program(ev, found.value, &found.path)?;
    build::register_sources(ev, &p.sources, &local(), options)?;
    let plan = build::plan(ev, &Root::paths(&p.roots))?;
    let paths = build::static_outputs(&plan, &p.roots).map(|mut paths| {
        paths.extend(p.sources.iter().map(StorePath::to_full_string));
        paths.sort_unstable();
        paths.dedup();
        paths
    });
    Ok((p, Box::new(plan), paths))
}

/// [`resolve`] with the attribute path the value was found at, which is
/// empty for an `--expr`/`--file` value (its cursor is a root of its own).
fn find(
    ev: &mut Evaluator,
    n: &Nix,
    what: &str,
    cwd: &[u8],
    args: Word,
    prefixes: installable::Prefixes,
) -> EvalResult<installable::Found> {
    let rootless = |value| installable::Found {
        value,
        path: Vec::new(),
    };
    // installable-attr-path.cc:parse: `.` is the whole value.
    let attr = if what == "." { "" } else { what };
    if let Some(e) = &n.expr {
        let root = ev.eval_string(e, cwd)?;
        return installable::find_along_attr_path(ev, root, attr, args).map(rootless);
    }
    if let Some(f) = &n.file {
        let p = lookup_file_arg(ev, f, cwd)?;
        let root = ev.eval_file(&p, Pos::NONE)?;
        return installable::find_along_attr_path(ev, root, attr, args).map(rootless);
    }
    check_flake_installable(what)
        .map_err(|why| Error::boxed(ErrorKind::Unsupported, why, Pos::NONE))?;
    ev.flake_lock = FlakeLock {
        no_update: n.no_update_lock_file,
        no_write: n.no_write_lock_file,
    };
    let (loc, fragment) = what.split_once('#').unwrap_or((what, ""));
    let fr = cli::flake_ref(loc, cwd)
        .map_err(|e| Error::boxed(ErrorKind::Unsupported, e.to_string(), Pos::NONE))?;
    let outputs = flake::outputs(ev, &fr)?;
    let mut found = installable::from_outputs(
        ev,
        outputs,
        loc,
        prefixes,
        fragment,
        installable::Want::First,
    )?;
    Ok(found.remove(0))
}

/// The targets as a cache entry's roots, one per installable. The outputs
/// are joined with a comma, which no output name can hold (store path names
/// are `[A-Za-z0-9+._?=-]`), so the installables stay apart: the n-th one
/// names its own out-link.
fn remember(targets: &[installable::Install]) -> Vec<(StorePath, Option<String>)> {
    (targets.iter())
        .map(|t| (t.drv.clone(), Some(t.outputs.join(","))))
        .collect()
}

fn remembered(roots: Vec<(StorePath, Option<String>)>) -> Vec<installable::Install> {
    (roots.into_iter())
        .map(|(drv, outputs)| installable::Install {
            drv,
            outputs: (outputs.iter())
                .flat_map(|o| o.split(','))
                .filter(|o| !o.is_empty())
                .map(str::to_string)
                .collect(),
        })
        .collect()
}

/// The `Root`s the plan and `BuildPathsWithResults` need, in target order.
fn flat_roots(targets: &[installable::Install]) -> Vec<Root> {
    (targets.iter())
        .flat_map(|t| {
            (t.outputs.iter()).map(|o| Root {
                drv: t.drv.clone(),
                output: o.clone(),
            })
        })
        .collect()
}

/// Uploads the closure, builds every target in one call, makes the symlinks
/// (command.cc:createOutLinks) and prints with `--print-out-paths`.
fn realise(
    n: &Nix,
    transport: &Transport,
    options: &Options,
    targets: &[installable::Install],
    plan: Plan,
) -> i32 {
    let roots = flat_roots(targets);
    let style = Style {
        quiet: n.c.quiet || !n.print_build_logs,
        ..Style::detect()
    };
    let mut d = match Dispatch::open(transport, options, plan, Provenance::off(), style) {
        Ok(d) => d,
        Err(e) => return e.report(),
    };
    let built = match d.realise(&roots, &|p: &StorePath| p.name().to_string()) {
        Ok(b) => b,
        Err(e) => return e.report(),
    };
    // a daemon client nix exits 1 on a failed build, whatever the status
    if d.d.exit != 0 {
        return 1;
    }
    let paths = match built.paths(&roots) {
        Ok(p) => p,
        Err(e) => return e.report(),
    };

    let cwd = cwd();
    let mut out = String::new();
    let mut links = Vec::new();
    let mut kept: Vec<(String, String)> = Vec::new();
    let mut at = 0;
    for (i, t) in targets.iter().enumerate() {
        for output in &t.outputs {
            let path = &paths[at];
            at += 1;
            if n.no_link {
                if !store_given(&n.c) {
                    links.push((path.clone(), None));
                    kept.push((format!("{i}!{output}"), path.clone()));
                }
            } else {
                // build.cc: the n-th installable adds `-n` from 1 on, an
                // output other than `out` adds `-<output>`.
                let mut link = n.out_link.clone();
                if i > 0 {
                    link.push_str(&format!("-{i}"));
                }
                if output != "out" {
                    link.push('-');
                    link.push_str(output);
                }
                let link = api::abs_pathbuf(&link, &cwd);
                links.push((path.clone(), Some(link)));
            }
            if n.print_out_paths {
                out.push_str(path);
                out.push('\n');
            }
        }
    }
    if let Err(e) = d.d.out_links(&links) {
        return e.report();
    }
    // `--no-link` keeps a root instead of nothing, as `nix-build --no-out-link`
    // does (src/cli/classic/build.rs, docs/reference/divergences.md)
    let mut key: Vec<Vec<u8>> = vec![b"nix build".to_vec(), cwd];
    key.extend(n.installables.iter().map(|i| i.as_bytes().to_vec()));
    key.extend(
        n.file
            .iter()
            .chain(n.expr.iter())
            .map(|s| s.as_bytes().to_vec()),
    );
    devenv::keep_outputs(&local(), &key, &kept);
    render::bytes(out.as_bytes());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn eval_takes_print_build_logs() {
        assert!(parse_eval(&args(&["-L", "--expr", "1"])).is_ok());
        assert!(parse_eval(&args(&["--print-build-logs", "--expr", "1"])).is_ok());
    }

    #[test]
    fn log_level_flags_are_global() {
        assert!(!parse_build(&args(&["--verbose", ".#a"])).unwrap().c.quiet);
        assert!(parse_build(&args(&["-v", ".#a"])).is_ok());
        assert!(parse_eval(&args(&["--verbose", "--expr", "1"])).is_ok());
        assert!(parse_build(&args(&["--quiet", ".#a"])).unwrap().c.quiet);
        assert_eq!(find_sub(&args(&["--verbose", "build", ".#a"])), Ok(1));
    }

    #[test]
    fn print_dev_env_takes_the_global_flags() {
        let xp = |name: &str| (name.to_string(), "nix-command flakes".to_string());
        let before = args(&[
            "--extra-experimental-features",
            "nix-command flakes",
            "print-dev-env",
        ]);
        assert_eq!(find_sub(&before), Ok(2));
        let n = parse_dev_env(&before[..2]).unwrap();
        assert!(n.installables.is_empty());
        assert_eq!(n.c.flags.overrides, [xp("extra-experimental-features")]);
        let after = args(&[
            ".#a",
            "--experimental-features",
            "nix-command flakes",
            "--json",
        ]);
        let n = parse_dev_env(&after).unwrap();
        assert_eq!(n.installables, [".#a"]);
        assert!(n.json);
        assert_eq!(n.c.flags.overrides, [xp("experimental-features")]);
        let option = args(&[
            "--option",
            "extra-experimental-features",
            "nix-command flakes",
        ]);
        let n = parse_dev_env(&option).unwrap();
        assert_eq!(n.c.flags.overrides, [xp("extra-experimental-features")]);
        for line in [
            &["--expr", "1"][..],
            &["-f", "a.nix"],
            &[".#a", ".#b"],
            &["--profile", "p"],
            &[".#shell^out"],
        ] {
            assert!(parse_dev_env(&args(line)).is_err(), "{line:?}");
        }
        let source = format!("{}/abc-source", store_dir());
        assert!(parse_dev_env(&args(&[&source])).is_err());
        assert!(parse_dev_env(&args(&[&format!("path:{source}")])).is_ok());
    }

    #[test]
    fn flake_registry_is_the_setting() {
        let n = parse_build(&args(&["--flake-registry", "", ".#a"])).unwrap();
        let set = ("flake-registry".to_string(), String::new());
        assert!(n.c.flags.overrides.contains(&set));
        let n = parse_eval(&args(&["--flake-registry", "/r.json", "--expr", "1"])).unwrap();
        let set = ("flake-registry".to_string(), "/r.json".to_string());
        assert!(n.c.flags.overrides.contains(&set));
        let before = args(&["--flake-registry", "", "eval", "--expr", "1"]);
        assert_eq!(find_sub(&before), Ok(2));
    }
}
