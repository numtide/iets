//! `iets print-dev-env`: the shell environment of a flake's devShell.

use std::sync::Arc;

use crate::api::installable::{self, drv_roots};
use crate::api::{self, build};
use crate::build::backend::{Backend, Batch, Job, Worker};
use crate::build::upload::{PlanUpload, Uploader};
use crate::builtins::derivation::{DrvInfo, load_drv, load_drv_traced};
use crate::cli::help::{arg_error, each_arg};
use crate::cli::{
    self, EvalArgs, Input, Outcome, Run, abs_path, cwd, evaluate, parse_eval_args_with_overrides,
    render, report, run_for,
};
use crate::devenv::{self, BuildEnvironment, CachedResult};
use crate::error::{self, Error as CrateError};
use crate::eval::{Error, ErrorKind, EvalConfig, Evaluator, Pos};
use crate::provenance::Provenance;
use crate::remote::event::Event;
use crate::remote::worker::{self, Connection, Transport, failed_event};
use crate::session::Session;
use crate::store::nar;
use crate::store::path::{StorePath, store_dir};
use crate::store::source::SourceOrigin;
use crate::sys::{OsStrExt, tmp};
use crate::trace::run::Cache;
use crate::trace::store::Part;
use crate::{cachefs, config, log};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;
use std::{fs, slice, str};

struct DevEnvArgs {
    transport: Transport,
    /// `nix develop`'s `-j`, `--cores` and the rest; the defaults natively.
    options: worker::Options,
    gc_root: GcRoot,
}

/// Where the root of a shell's environment goes. A caller that named a path
/// owns it: the path is a contract and a failure is the command's. Where
/// nothing was named, `nix develop` takes a link in iets's roots store, and
/// that one is best effort — see `keep_root`.
pub enum GcRoot {
    None,
    /// `print-dev-env --gc-root PATH`, absolute.
    Given(PathBuf),
    /// A link in iets's roots store, from `shell_root`.
    Store(PathBuf),
}

impl GcRoot {
    /// The path the caller named, which also holds the `-attrs` directory the
    /// rc script points at. A link in the roots store is not one.
    fn given(&self) -> Option<&Path> {
        match self {
            GcRoot::Given(p) => Some(p),
            _ => None,
        }
    }

    /// Points this run's root at `out_path`.
    fn register(
        &self,
        transport: &Transport,
        out_path: &str,
        conn: Option<&mut Connection>,
    ) -> error::Result<()> {
        match self {
            GcRoot::None => Ok(()),
            GcRoot::Given(p) => ensure_gc_root(transport, p, out_path, conn, true),
            GcRoot::Store(p) => {
                keep_root(transport, p, out_path, conn);
                Ok(())
            }
        }
    }
}

/// The root `nix develop` keeps for the flake installable `f`. It has no flag
/// for one, so it keeps one of its own: the `-env` output references the whole
/// shell, so a single link holds it, keyed on the flake directory and the
/// attribute path — two flakes on one machine keep two roots, two shells of one
/// flake keep two, and one shell replaces its own in place
/// (`docs/explanation/caching.md`). `NIX_GCROOT` is not this root: that one
/// holds the closure only while the shell runs, which is what nix does with it.
pub fn flake_shell_root(f: &str, transport: &Transport) -> GcRoot {
    let Ok(fr) = api::flake_ref(f, &cwd()) else {
        return GcRoot::None;
    };
    let attr = fr.attr.join(".");
    let parts: [&[u8]; 3] = [b"develop", fr.dir.as_os_str().as_bytes(), attr.as_bytes()];
    shell_root(transport, &parts).map_or(GcRoot::None, GcRoot::Store)
}

/// The link iets keeps for a shell of its own accord, named by `parts` as
/// `nix fmt`'s is (`src/cli/classic/fmt.rs`). `None` when the `shell-gc-root`
/// setting is off, when the daemon is not local — only a local daemon takes a
/// root — or when no cache root is known.
pub(crate) fn shell_root(transport: &Transport, parts: &[&[u8]]) -> Option<PathBuf> {
    if !shell_roots(transport) {
        return None;
    }
    cachefs::root_link(None, parts)
}

/// Whether a shell keeps a root of its own: the `shell-gc-root` setting
/// (`docs/reference/settings.md`), and a local daemon, the only kind that takes
/// one. Ask before doing the work a root needs.
pub(crate) fn shell_roots(transport: &Transport) -> bool {
    own_root(Session::current().settings().shell_gc_root, transport)
}

/// The same question for a build's outputs, under `build-gc-root`.
fn build_roots(transport: &Transport) -> bool {
    own_root(Session::current().settings().build_gc_root, transport)
}

/// `on` is the setting that allows the root; only a local daemon takes one.
fn own_root(on: bool, transport: &Transport) -> bool {
    on && matches!(transport, crate::remote::worker::Transport::Unix(_))
}

/// Keeps the outputs a build printed alive under roots of iets's own: one
/// link in the roots store per output, named by `key` — where the command ran
/// and what it was asked to build — and by the name that tells two outputs of
/// one run apart, so a second run of the same command replaces its own roots in
/// place. A caller that named a path of its own does not come here: one root
/// per thing (`docs/explanation/caching.md`).
pub(crate) fn keep_outputs(transport: &Transport, key: &[Vec<u8>], outputs: &[(String, String)]) {
    if outputs.is_empty() || !build_roots(transport) {
        return;
    }
    let mut conn = Connection::open(transport, &mut |_| {}).ok();
    let mut parts: Vec<&[u8]> = key.iter().map(|p| p.as_slice()).collect();
    parts.push(b"");
    for (name, path) in outputs {
        let last = parts.len() - 1;
        parts[last] = name.as_bytes();
        let Some(link) = cachefs::root_link(None, &parts) else {
            return;
        };
        keep_root(transport, &link, path, conn.as_mut());
    }
}

/// Links `out_path` at `link` in the roots store, registers the link with the
/// daemon and marks it used, so the TTL sweep keeps the roots of the shells
/// somebody still enters. Best effort and silent: classic mode prints
/// what nix prints, byte for byte, so a root a daemon will not take costs the
/// root and nothing else.
pub(crate) fn keep_root(
    transport: &Transport,
    link: &Path,
    out_path: &str,
    conn: Option<&mut Connection>,
) {
    if let Some(dir) = link.parent()
        && fs::create_dir_all(dir).is_err()
    {
        return;
    }
    if ensure_gc_root(transport, link, out_path, conn, false).is_ok() {
        cachefs::touch_link(link);
    }
}

/// Build events on the daemon connection: log lines are printed live with `--timings`,
/// else kept and printed only when the build fails.
struct EventSink {
    live: bool,
    log: Vec<String>,
    failed: Option<String>,
    prov: Provenance,
}

impl EventSink {
    fn event(&mut self, e: Event) {
        match e {
            Event::Log(l) => {
                let line = self.prov.rewrite_str(&String::from_utf8_lossy(&l.line));
                if self.live {
                    log::line(&format!("iets: {line}"));
                } else {
                    self.log.push(line);
                }
            }
            Event::Started(s) if self.live => match self.prov.started(&s.drv_path) {
                Some(l) => log::line(&format!("iets: {l}")),
                None => log::line(&format!("iets: building {}", s.drv_path)),
            },
            Event::Failed(f) => {
                self.failed = Some(match self.prov.failed(&f.drv_path, &f.reason) {
                    Some(l) => l.trim_start_matches("error: ").to_string(),
                    None => format!(
                        "build of {} failed: {}",
                        f.drv_path,
                        self.prov.rewrite_str(&f.reason)
                    ),
                });
            }
            _ => {}
        }
    }

    fn dump(&self) {
        for l in &self.log {
            log::line(&format!("iets: {l}"));
        }
    }
}

/// `iets print-dev-env`: the bash `nix print-dev-env` prints for a flake's shell, from the
/// in-memory shell derivation through a Nix daemon. See docs/reference/commands.md.
pub fn cmd_print_dev_env(argv: &[String]) -> i32 {
    let mut url: Option<String> = None;
    let mut gc_root: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut flake: Option<String> = None;
    let mut entry_to: Option<String> = None;
    each_arg(argv, |s, next| match s {
        "--builder" => url = Some(next()),
        "--gc-root" => gc_root = Some(next()),
        "--entry-to" => entry_to = Some(next()),
        "--option" => rest.extend([s.to_string(), next(), next()]),
        "--workers"
        | "--cache-dir"
        | "--cache-base-dir"
        | "-I"
        | "--include"
        | "--log-format"
        | "--experimental-features"
        | "--extra-experimental-features" => {
            let v = next();
            rest.extend([s.to_string(), v]);
        }
        s if s.starts_with('-') => rest.push(s.to_string()),
        s => {
            if let Some(old) = flake.replace(s.to_string()) {
                arg_error(format!("one FLAKEREF only, got '{old}' and '{s}'"))
            }
        }
    });
    let (mut a, overrides) = parse_eval_args_with_overrides(&rest);
    a.input = Some(Input::Flake(flake.unwrap_or_else(|| ".".into())));
    // The environment runs here. Unless --builder names a daemon, use
    // the configured store, independently of the builder setting.
    let applied: &[&str] = if url.is_none() { &["store"] } else { &[] };
    let cfg = match config::Config::load_native_with(&overrides, applied) {
        Ok(cfg) => cfg,
        Err(e) => return e.report(),
    };
    let url = url.unwrap_or_else(|| cfg.store());
    // imports build there too
    a.builder = Some(url.clone());
    let Some(transport) = Transport::parse(&url) else {
        return CrateError::Usage(
            "print-dev-env needs a Nix daemon: --builder daemon, unix:///path or ssh-ng://host"
                .into(),
        )
        .report();
    };
    let cwd = cwd();
    let gc_root = match gc_root {
        Some(r) => GcRoot::Given(PathBuf::from(
            <std::ffi::OsStr as crate::sys::OsStrExt>::from_bytes(&abs_path(&r, &cwd)),
        )),
        None => GcRoot::None,
    };
    if matches!(transport, crate::remote::worker::Transport::Grpc(_)) {
        return CrateError::Usage("print-dev-env needs a Nix daemon; grpc:// only builds".into())
            .report();
    }
    if gc_root.given().is_some() && !matches!(transport, crate::remote::worker::Transport::Unix(_))
    {
        return CrateError::Usage("--gc-root needs a local daemon (daemon or unix://)".into())
            .report();
    }
    let options = worker::Options::default();
    let d = DevEnvArgs {
        transport,
        options,
        gc_root,
    };

    let t0 = Instant::now();
    let run = run_for(&a).cached(&a, "print-dev-env");
    let hit = cached_env(&run, &d, a.timings);
    // the caller asked where this run's entry lives, so it can hand that to
    // `iets cache paths` instead of deriving the key a second time: the one a
    // hit read, which may be in the read-only base, else the one this run writes
    if let Some(f) = &entry_to {
        let Some(cache) = &run.cache else {
            return error::Error::Cache(
                "--entry-to needs the tracing cache, and this run has none".into(),
            )
            .report();
        };
        let Some(path) = cache.entry_path(hit.is_some()) else {
            return error::Error::Cache(
                "--entry-to has no entry to name: no tracing-cache entry answers this \
                 run, and it cannot write one (--cache-read-only, or no usable --cache-dir)"
                    .into(),
            )
            .report();
        };
        if let Err(e) = fs::write(f, path.as_os_str().as_encoded_bytes()) {
            return error::Error::Io {
                context: format!("--entry-to '{f}'"),
                source: e,
            }
            .report();
        }
    }
    if let Some(hit) = hit {
        return print_env(hit, a.timings, t0).map_or_else(|e| e.report(), |()| 0);
    }
    // Native errors keep their source position and trace, including Unsupported.
    cli::run_parallel(run, move |ev, cache| {
        match dev_env_full(ev, a, &d, cache, t0) {
            Ok(()) => 0,
            Err(CrateError::Eval(e)) => report(ev, &e),
            Err(e) => e.report(),
        }
    })
}

/// `nix print-dev-env` in classic mode: `iets print-dev-env` on `base`, the
/// configuration of the classic settings, with their store and options.
pub fn classic_print_dev_env(
    base: EvalConfig,
    a: EvalArgs,
    transport: Transport,
    options: worker::Options,
) -> Outcome<()> {
    let t0 = Instant::now();
    let run = Run::on(base).workers(a.workers).cached(&a, "print-dev-env");
    let d = DevEnvArgs {
        transport,
        options,
        gc_root: GcRoot::None,
    };
    if let Some(hit) = cached_env(&run, &d, a.timings) {
        let printed = print_env(hit, a.timings, t0);
        return printed.map_or_else(|e| Outcome::Failed(e.report()), Outcome::Ok);
    }
    cli::run_reported(run, move |ev, cache| dev_env_full(ev, a, &d, cache, t0))
}

/// A cached environment, if its output and files are still available: the
/// script to print, which the caller prints once nothing else can fail, so a
/// run that fails prints nothing.
fn cached_env(run: &Run, d: &DevEnvArgs, timings: bool) -> Option<error::Result<Vec<u8>>> {
    run.hit(|c| {
        let bytes = c.part(Part::Result)?;
        let hit = CachedResult::decode(&bytes)?;
        let files_present = (!matches!(d.transport, Transport::Unix(_))
            || Path::new(&hit.out_path).exists())
            && hit.files.iter().all(|f| f.exists());
        let valid = if files_present {
            dev_env_hit(d, &hit.out_path)
        } else {
            Ok(false)
        };
        match valid {
            Ok(true) => {
                c.replay_warnings();
                Some(Ok(hit.bytes))
            }
            Ok(false) => {
                if timings {
                    eprintln!("cache: env output '{}' is gone, rebuilding", hit.out_path);
                }
                None
            }
            Err(e) => Some(Err(e)),
        }
    })
}

/// Prints the script [`cached_env`] found.
fn print_env(hit: error::Result<Vec<u8>>, timings: bool, t0: Instant) -> error::Result<()> {
    render::bytes_lossy(&hit?);
    if timings {
        eprintln!("total: {:.3}s", t0.elapsed().as_secs_f64());
    }
    Ok(())
}

/// The cache key is shared between stores. Even a local file can belong
/// to a different daemon, so check the output before reusing it.
fn dev_env_hit(d: &DevEnvArgs, out_path: &String) -> error::Result<bool> {
    let mut conn = Connection::open(&d.transport, &mut |_| {})?;
    if conn
        .query_valid_paths(slice::from_ref(out_path), &mut |_| {})?
        .is_empty()
    {
        return Ok(false);
    }
    d.gc_root
        .register(&d.transport, out_path, Some(&mut conn))?;
    Ok(true)
}

/// indirect-root-store.cc:addPermRoot: a symlink at `root` to `out_path`, then
/// `AddIndirectRoot`. Caller-specified roots require registration even when
/// the existing link points to the requested output.
pub(crate) fn ensure_gc_root(
    transport: &Transport,
    root: &Path,
    out_path: &str,
    conn: Option<&mut Connection>,
    register_existing: bool,
) -> error::Result<()> {
    if root.starts_with(store_dir()) {
        return Err(CrateError::Usage(format!(
            "creating a garbage collector root ({}) in the Nix store is forbidden",
            root.display()
        )));
    }
    if fs::read_link(root).ok().as_deref() == Some(Path::new(out_path)) {
        if !register_existing {
            return Ok(());
        }
    } else {
        if !worker::root_is_replaceable(root) {
            return Err(CrateError::Usage(format!(
                "cannot create symlink {}; already exists",
                root.display()
            )));
        }
        worker::replace_symlink(out_path, root)
            .map_err(|e| CrateError::io(format!("cannot create {}", root.display()), e))?;
    }
    let mut opened;
    let conn = match conn {
        Some(c) => c,
        None => {
            opened = Connection::open(transport, &mut |_| {})?;
            &mut opened
        }
    };
    conn.add_indirect_root(root, &mut |_| {})
}

/// What the `-env` build produced: the environment `get-env.sh` dumped, the output that
/// holds it (`nix develop` makes it `NIX_GCROOT`), and the shell derivation's builder.
pub struct DevEnv {
    pub env: BuildEnvironment,
    pub out_path: String,
    /// `<store path>/bin/bash`: the bash the shell was built with.
    pub builder: String,
    /// When the daemon phase started, for the caller's `--timings` line.
    t1: Instant,
}

/// `print-dev-env` without the printing: the build environment of the flake installable
/// `a.input` names, on `base`. `nix develop` (src/cli/classic/develop.rs) uses this.
pub fn dev_env(
    base: EvalConfig,
    a: EvalArgs,
    transport: Transport,
    options: worker::Options,
    gc_root: GcRoot,
) -> Outcome<DevEnv> {
    let d = DevEnvArgs {
        transport,
        options,
        gc_root,
    };
    let mut run = Run::on(base).workers(a.workers);
    // a hit reads the environment out of the local store, so only a local
    // daemon gets an entry
    if matches!(d.transport, crate::remote::worker::Transport::Unix(_)) {
        run = run.cached(&a, "develop");
    }
    if let Some(result) = run.hit(|c| {
        let env = remembered_env(&c.part(Part::Result)?)?;
        match dev_env_hit(&d, &env.out_path) {
            Ok(true) => {
                c.replay_warnings();
                Some(Outcome::Ok(env))
            }
            Ok(false) => None,
            Err(e) => Some(Outcome::Failed(e.report())),
        }
    }) {
        return result;
    }
    cli::run_reported(run, move |ev, cache| {
        let env = dev_env_build(ev, a, &d)?;
        if let Some(c) = cache {
            c.write(
                ev,
                format!("{}\n{}", env.out_path, env.builder).as_bytes(),
                false,
            );
        }
        Ok(env)
    })
}

/// What a `develop` entry holds is the `-env` output and the shell's builder,
/// neither of which can hold a newline. The environment itself stays in the
/// output: an output that is gone is a miss, and the run builds it again.
fn remembered_env(result: &[u8]) -> Option<DevEnv> {
    let text = str::from_utf8(result).ok()?;
    let (out_path, builder) = text.split_once('\n')?;
    let env = BuildEnvironment::parse(&fs::read(out_path).ok()?).ok()?;
    Some(DevEnv {
        env,
        out_path: out_path.to_string(),
        builder: builder.to_string(),
        t1: Instant::now(),
    })
}

/// The cache-miss path: evaluate the shell, derive and build its `-env` derivation through
/// the daemon, read the environment, print it, and remember the bytes.
fn dev_env_full(
    ev: &mut Evaluator,
    a: EvalArgs,
    d: &DevEnvArgs,
    cache: Option<Cache>,
    t0: Instant,
) -> error::Result<()> {
    let (timings, json) = (a.timings, a.json);
    let cwd = cwd();
    let built = dev_env_build(ev, a, d)?;
    let (mut output, files) = if json {
        (
            serde_json::to_vec(&built.env.to_json())
                .map_err(|e| CrateError::Protocol(e.to_string()))?,
            Vec::new(),
        )
    } else {
        let attrs_dir = match d.gc_root.given() {
            Some(r) => PathBuf::from(format!("{}-attrs", r.display())),
            // only structured attributes are written there
            None if built.env.structured_attrs.is_none() => PathBuf::new(),
            None => tmp::private_dir("iets-dev-env-")?,
        };
        let outputs_dir =
            Path::new(<std::ffi::OsStr as crate::sys::OsStrExt>::from_bytes(&cwd)).join("outputs");
        let rc = devenv::make_rc_script(&built.env, &attrs_dir, &outputs_dir)?;
        (rc.script.into_bytes(), rc.files)
    };
    output.push(b'\n');
    if let Some(c) = &cache {
        c.write(
            ev,
            &CachedResult {
                out_path: built.out_path.clone(),
                files,
                bytes: output.clone(),
            }
            .encode(),
            false,
        );
    }
    if timings {
        eprintln!("daemon: {:.3}s", built.t1.elapsed().as_secs_f64());
    }
    render::bytes_lossy(&output);
    if timings {
        eprintln!("total: {:.3}s", t0.elapsed().as_secs_f64());
    }
    Ok(())
}

/// Evaluates the shell, derives and builds its `-env` derivation through the daemon and
/// reads the environment back. Keep evaluation errors for classic fallback.
fn dev_env_build(ev: &mut Evaluator, a: EvalArgs, d: &DevEnvArgs) -> error::Result<DevEnv> {
    let t0 = Instant::now();
    let timings = a.timings;
    let f = match &a.input {
        Some(Input::Flake(f)) => f.clone(),
        _ => arg_error("print-dev-env needs a FLAKEREF"),
    };
    let (loc, frag) = f.split_once('#').unwrap_or((f.as_str(), ""));
    let mut roots = Vec::new();
    let outputs = evaluate(
        ev,
        EvalArgs {
            input: Some(Input::Flake(loc.to_string())),
            ..a
        },
    )?;
    let mut found = installable::from_outputs(
        ev,
        outputs,
        loc,
        installable::Prefixes::DevShell,
        frag,
        installable::Want::First,
    )?;
    drv_roots(ev, found.remove(0).value, &mut roots)?;
    if roots.len() != 1 {
        let msg = format!(
            "'{f}' needs to evaluate to a single derivation, but it evaluated to {} derivations",
            roots.len()
        );
        return Err(Error::boxed(ErrorKind::Eval, msg, Pos::NONE).into());
    }
    let shell_path = roots[0].0.clone();
    let eval_time = t0.elapsed();

    let shell = load_drv(ev, &shell_path)?;
    let trace = ev.trace().clone();
    let mut loader = move |p: &StorePath| load_drv_traced(&trace, p);
    let env_drv =
        devenv::env_derivation(&shell, &mut ev.drv.hash_cache.lock().unwrap(), &mut loader)?;
    let text = env_drv.unparse()?;
    let env_path = env_drv.drv_path_for(&text)?;
    let mut references = env_drv.input_srcs;
    references.extend(env_drv.input_drvs.into_keys());
    ev.drv.drvs.insert(
        env_path.clone(),
        DrvInfo {
            outputs: env_drv.outputs.keys().cloned().collect(),
            references,
            aterm: Some(Arc::new(text)),
            pos: None,
            attr: None,
            source: None,
        },
    );
    ev.known.add(
        devenv::get_env_sh_path(),
        SourceOrigin::text(devenv::GET_ENV_SH.as_bytes().to_vec(), BTreeSet::new()),
    );
    let mut out_paths = Vec::new();
    for (name, out) in &env_drv.outputs {
        match out.path(&env_drv.name, name)? {
            Some(p) => out_paths.push(p.to_string()),
            None => {
                return Err(CrateError::Store(
                    "content-addressed shells are not supported".into(),
                ));
            }
        }
    }
    if timings {
        eprintln!(
            "eval: {} derivations, {:.3}s\nenv drv: {env_path}",
            ev.counts().derivations,
            eval_time.as_secs_f64()
        );
    }

    let t1 = Instant::now();
    let mut sink = EventSink {
        live: timings,
        log: Vec::new(),
        failed: None,
        prov: Provenance::snapshot(ev),
    };
    let mut w = Worker::open(&d.transport, &d.options, &mut |e| sink.event(e))?;
    let valid = w
        .conn
        .query_valid_paths(&out_paths, &mut |e| sink.event(e))?;
    if valid.len() != out_paths.len() {
        let t2 = Instant::now();
        let plan = build::plan(ev, slice::from_ref(&env_path))?;
        let plan_time = t2.elapsed();
        PlanUpload::new(&plan, &build::locate_store).upload(
            &mut w,
            slice::from_ref(&env_path),
            &mut |e| sink.event(e),
        )?;
        let job = Job {
            drv: env_path.clone(),
            outputs: Vec::new(),
        };
        let batch = Batch {
            jobs: slice::from_ref(&job),
            drvs: &|_| Ok(Vec::new()),
        };
        for s in w.submit(&batch, &mut |e| sink.event(e))?.values() {
            if !s.ok {
                sink.event(failed_event(&env_path.to_string(), &s.reason));
            }
        }
        if let Some(why) = &sink.failed {
            sink.dump();
            return Err(CrateError::Protocol(why.clone()));
        }
        if timings {
            eprintln!("{}", w.report(&plan, plan_time));
        }
    } else if timings {
        eprintln!(
            "daemon: env output already valid, {:.3}s",
            t1.elapsed().as_secs_f64()
        );
    }

    let (out_path, bytes) = read_env_output(&d.transport, &mut w.conn, &out_paths, &mut sink)?;
    let env = devenv::BuildEnvironment::parse(&bytes)?;
    d.gc_root
        .register(&d.transport, &out_path, Some(&mut w.conn))?;
    drop(w);
    Ok(DevEnv {
        env,
        out_path,
        builder: shell.builder.clone(),
        t1,
    })
}

/// develop.cc:getDerivationEnvironment, after the build: the first output (by name) whose
/// file is not empty holds the JSON. A local daemon's output is read from disk; a remote one
/// arrives as a NAR.
fn read_env_output(
    transport: &Transport,
    conn: &mut Connection,
    out_paths: &[String],
    sink: &mut EventSink,
) -> error::Result<(String, Vec<u8>)> {
    for p in out_paths {
        let bytes = match transport {
            Transport::Unix(_) => {
                fs::read(p).map_err(|e| CrateError::io(format!("cannot read '{p}'"), e))?
            }
            Transport::Ssh { .. } | Transport::Grpc(_) => {
                let dir = tmp::private_dir("iets-dev-env-")?;
                let dest = dir.join(StorePath::parse(p)?.base_name());
                conn.nar_from_path(p, &mut |e| sink.event(e), &mut |r| {
                    nar::restore_path(r, &dest)
                })?;
                let bytes = fs::read(&dest)?;
                let _ = fs::remove_dir_all(&dir);
                bytes
            }
        };
        if !bytes.is_empty() {
            return Ok((p.clone(), bytes));
        }
    }
    Err(CrateError::Protocol(
        "get-env.sh failed to produce an environment".into(),
    ))
}
