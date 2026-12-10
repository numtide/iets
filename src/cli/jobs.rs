//! `iets eval-jobs`: flags, the three process roles, and the summary.

use crate::api::proto::{
    OutputFormat, ProtoSinkTarget, StreamMeta, end_jobs_proto_run, eval_options_fingerprint,
    eval_source_root, new_run_id, parse_run_id, run_id_arg, run_jobs_proto, run_jobs_proto_worker,
    validate_submit_endpoint,
};
use crate::api::{ArgKind, auto_args_with, last_auto_args};
use crate::session::exit;

use crate::cli::help::{self, arg_error};
use crate::cli::{self, EvalArgs, Input, abs_path, cwd, evaluate, render, report, run_for};
use crate::config::Config;
use crate::error::{self, Error as CrateError};
use crate::eval::{Error, ErrorKind, Evaluator, Pos};
use crate::jobs::cache::Resolver;
use crate::jobs::collector::{
    MSG_NIX_CONFIG, Out, Sink, peak_rss_mb, run_collector, run_worker, write_out,
};
use crate::jobs::emit::Emitter;
use crate::jobs::instantiate::{self, Instantiator, Store};
use crate::jobs::{self, Line, Opts};
use crate::remote::worker::{self, Connection, Transport};
use crate::runtime::Word;
use crate::session::{self, Session};
use crate::{argv, config, ignored, log};
use std::collections::BTreeMap;
use std::io::{self, BufWriter, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread::Builder;
use std::time::Instant;
use std::{fs, mem};

/// nix-eval-jobs's `MyArgs::DEFAULT_MAX_MEMORY_SIZE` (eval-args.hh:18): an
/// arena without a GC cannot shed a walked subtree, so the default needs
/// the same process boundary nix-eval-jobs has.
const DEFAULT_MAX_MEMORY_MB: u64 = 4096;

/// `iets eval-jobs`'s own flags; everything else goes to `parse_eval_args`.
struct JobsArgs {
    opts: Opts,
    check_cache_status: bool,
    gc_roots_dir: Option<PathBuf>,
    eval_store: String,
    apply: Option<String>,
    select: Option<String>,
    /// `--max-memory-size MB`: worker processes restarted above it;
    /// `0` is one process with no ceiling.
    max_memory: u64,
    /// True when the caller explicitly passed `--max-memory-size`.
    max_memory_set: bool,
    /// File and stdin bindings, indexed by their position among all auto arguments.
    sources: BTreeMap<usize, Source>,
    worker: bool,
    flake: bool,
    /// `--max-jobs`: caps the builds of imports.
    max_jobs: Option<String>,
    /// Its own flag, not `EvalArgs::pure`: nix-eval-jobs.cc lets it beat `--flake`.
    impure: bool,
    quiet: bool,
    /// `--format json|proto|proto-json` (defaults to `json`).
    format: OutputFormat,
    /// `--submit URL`: negotiate and stream instantiated derivations to a ConnectRPC
    /// `iets.eval.v1.EvalSubmissionService` server.
    submit: Option<String>,
    /// A `--submit` worker's run, which its collector ends
    /// (`StreamHeader.run_id`).
    run_id: Option<Vec<u8>>,
}

enum Source {
    /// `--arg-from-file NAME PATH`, the flag at `flag` of the arguments.
    /// `captured` is what a `--submit` collector read once for its whole
    /// run, which its workers get instead of the file.
    File {
        flag: usize,
        path: String,
        captured: Option<Vec<u8>>,
    },
    Stdin {
        flag: usize,
        contents: String,
    },
}

impl Source {
    fn read(&self) -> error::Result<Vec<u8>> {
        match self {
            Self::File {
                captured: Some(bytes),
                ..
            } => Ok(bytes.clone()),
            Self::File { path, .. } => fs::read(argv::os(path))
                .map_err(|e| CrateError::io(format!("cannot read '{path}'"), e)),
            Self::Stdin { .. } => read_stdin(),
        }
    }
}

fn read_stdin() -> error::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|e| CrateError::io("cannot read stdin", e))?;
    Ok(bytes)
}

/// Nix visits the surviving bindings in the byte order of its autoArgs map.
fn job_arg_order(args: &[(Vec<u8>, ArgKind)]) -> Vec<usize> {
    let mut order = last_auto_args(args);
    order.sort_unstable_by_key(|&i| args[i].0.as_slice());
    order
}

impl JobsArgs {
    fn proto_mode(&self) -> bool {
        self.format != OutputFormat::Json || self.submit.is_some()
    }

    fn collector(&self) -> bool {
        if self.worker || cfg!(target_os = "wasi") || self.max_memory == 0 {
            return false;
        }
        if self.proto_mode() {
            // Proto mode defaults to single-process multi-threaded evaluation
            // (one shared arena, one stream). Explicit `--max-memory-size N`
            // paired with `--submit` opts into worker-process restarts.
            return self.submit.is_some() && self.max_memory_set;
        }
        true
    }
}

fn parse_jobs_args(argv: &[String]) -> (JobsArgs, EvalArgs) {
    let mut j = JobsArgs {
        opts: Opts {
            force_recurse: false,
            meta: false,
            show_input_drvs: false,
            no_instantiate: false,
            constituents: false,
            chunks: 1,
            chunk: 0,
            chunk_depth: 2,
            provenance: false,
            proto_only: false,
        },
        check_cache_status: false,
        gc_roots_dir: None,
        eval_store: "daemon".into(),
        apply: None,
        select: None,
        max_memory: DEFAULT_MAX_MEMORY_MB,
        max_memory_set: false,
        sources: BTreeMap::new(),
        worker: false,
        flake: false,
        max_jobs: None,
        impure: false,
        quiet: false,
        format: OutputFormat::Json,
        submit: None,
        run_id: None,
    };
    let unsupported = |flag: &str, why: &str| -> ! {
        exit(
            CrateError::Unsupported(format!(
                "{flag} is not supported by iets: {why} ('iets help commands')"
            ))
            .report(),
        )
    };
    let (a, overrides) = cli::parse_eval_args_with(argv, |flag, s, next, f| {
        let num = |v: String| {
            v.parse::<u64>()
                .unwrap_or_else(|_| arg_error(format!("{s} wants a number, got '{v}'")))
        };
        match s {
            "--force-recurse" => j.opts.force_recurse = true,
            "--meta" => j.opts.meta = true,
            "--show-input-drvs" => j.opts.show_input_drvs = true,
            "--no-instantiate" => j.opts.no_instantiate = true,
            "--constituents" => j.opts.constituents = true,
            "--provenance" => j.opts.provenance = true,
            "--check-cache-status" => j.check_cache_status = true,
            "--chunks" => j.opts.chunks = (num(next()) as u32).max(1),
            "--chunk" => j.opts.chunk = num(next()) as u32,
            "--chunk-depth" => j.opts.chunk_depth = num(next()) as u32,
            "--max-memory-size" => {
                j.max_memory = num(next());
                j.max_memory_set = true;
            }
            "--apply" => j.apply = Some(next()),
            "--select" => j.select = Some(next()),
            "--gc-roots-dir" => {
                let d = next();
                let cwd = cwd();
                j.gc_roots_dir = Some(PathBuf::from(
                    <std::ffi::OsStr as crate::sys::OsStrExt>::from_bytes(&abs_path(&d, &cwd)),
                ));
            }
            "--eval-store" => j.eval_store = next(),
            "--max-jobs" | "-j" => {
                let v = next();
                if let Err(e) = config::check_value("max-jobs", &v) {
                    arg_error(format!("{s}: {e}"))
                }
                j.max_jobs = Some(v);
            }
            "--flake" => j.flake = true,
            "--impure" => j.impure = true,
            "--worker" => j.worker = true,
            // The collector shields forwarded operands from global option parsing.
            "--" if flag == 1 && argv.first().is_some_and(|arg| arg == "--worker") => {}
            "--quiet" => j.quiet = true,
            "--format" => {
                let raw = next();
                j.format = OutputFormat::parse(&raw).unwrap_or_else(|| {
                    arg_error(format!(
                        "unknown --format '{raw}': expected json, proto, or proto-json"
                    ))
                });
            }
            "--submit" => j.submit = Some(next()),
            // what a `--submit` collector passes its workers
            "--iets-jobs-run-id" if j.worker => {
                let arg = next();
                j.run_id = Some(parse_run_id(&arg).unwrap_or_else(|e| arg_error(e.to_string())));
            }
            "--verbose" | "--debug" => ignored::flag(s, ignored::ONE_LOG_LEVEL),
            "--override-input" | "--override-flake" => unsupported(
                s,
                "iets evaluates locked flakes only; an override makes the lock file incomplete",
            ),
            "--repair" => unsupported(s, "iets does not write or repair store paths"),
            "--arg-from-file" | "--arg-from-stdin" => {
                let name = next();
                let source = if s == "--arg-from-file" {
                    Source::File {
                        flag,
                        path: next(),
                        captured: None,
                    }
                } else {
                    Source::Stdin {
                        flag,
                        contents: String::new(),
                    }
                };
                j.sources.insert(f.args.len(), source);
                f.args
                    .push((argv::into_bytes(name), ArgKind::Str(String::new())));
            }
            _ => return false,
        }
        true
    });
    if j.worker {
        ignored::hush();
    }
    Config::load_native(&overrides).unwrap_or_else(|e| exit(e.report()));
    (j, a)
}

/// Only the collector owns the original stdin. Its restarted workers get
/// the captured value and open their own file operands, except under
/// `--submit`: there every worker's stream is part of one run, whose
/// fingerprint says what the files held, so a file is read once here too. A
/// binding a later one shadows is not read. Called once the flags are known
/// to go together, so a usage error does not wait for stdin.
fn capture_collector_sources(j: &mut JobsArgs, a: &EvalArgs) -> error::Result<()> {
    if !j.collector() {
        return Ok(());
    }
    let capture_files = j.proto_mode();
    for i in job_arg_order(&a.args) {
        match j.sources.get_mut(&i) {
            Some(Source::Stdin { contents, .. }) => {
                *contents = argv::encode_bytes(&read_stdin()?);
            }
            Some(src @ Source::File { .. }) if capture_files => {
                let bytes = src.read()?;
                if let Source::File { captured, .. } = src {
                    *captured = Some(bytes);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// A worker process's arguments: `argv` with each parsed `--arg-from-stdin`
/// replaced by the `--argstr` the main process read for it. A worker's
/// stdin is the collector's pipe, so it cannot read the value itself. A
/// `--submit` collector does the same for each `--arg-from-file`, so every
/// worker of the run binds the bytes its fingerprint says. When a value was
/// captured, the second value is true, and the arguments, which hold it,
/// reach each worker through its startup pipe instead of its command line.
fn worker_argv(argv: &[String], j: &mut JobsArgs, own: &[String]) -> (Vec<String>, bool) {
    // `--iets-option` left `argv` before this command saw it, and a worker
    // reads its own settings, so the triples go back on here
    let mut out: Vec<String> = Session::current().settings().option_argv();
    // The collector already extracted every global option. Its captured stdin
    // can contain exactly "--iets-option", which must reach the worker as data.
    out.push("--".to_string());
    // the collector's own flags for its workers, before the user's arguments
    out.extend_from_slice(own);
    let mut start = 0;
    let mut private = false;
    for source in j.sources.values_mut() {
        // the flag, its name, and a file's path give way to the value
        let (flag, value, end) = match source {
            Source::Stdin { flag, contents } => {
                private = true;
                (*flag, mem::take(contents), *flag + 2)
            }
            Source::File {
                flag,
                captured: Some(bytes),
                ..
            } => {
                private = true;
                (*flag, argv::encode_bytes(bytes), *flag + 3)
            }
            Source::File { .. } => continue,
        };
        out.extend_from_slice(&argv[start..flag]);
        out.extend(["--argstr".to_string(), argv[flag + 1].clone(), value]);
        start = end;
    }
    out.extend_from_slice(&argv[start..]);
    (out, private)
}

/// nix-eval-jobs.cc:validateIncompatibleFlags.
fn check_jobs_args(j: &JobsArgs) -> error::Result<Option<Transport>> {
    if j.opts.chunk >= j.opts.chunks {
        return Err(CrateError::Usage("--chunk must be below --chunks".into()));
    }
    if j.proto_mode() {
        if cfg!(target_os = "wasi") {
            return Err(CrateError::Usage(
                "proto output (--format proto or proto-json, and --submit) is not supported on this platform"
                    .into(),
            ));
        }
        if j.submit.is_some() && j.format != OutputFormat::Json {
            return Err(CrateError::Usage(
                "--submit cannot be combined with --format proto or --format proto-json".into(),
            ));
        }
        if j.submit.is_none() && j.max_memory_set && j.max_memory > 0 {
            return Err(CrateError::Usage(
                "--max-memory-size > 0 cannot be combined with --format proto or --format proto-json (stdout uses a single handle table); pass --max-memory-size 0 or use --submit"
                    .into(),
            ));
        }
        // a worker streams to the server itself; stdout has one handle table
        if j.worker && j.submit.is_none() {
            return Err(CrateError::Usage(
                "--worker with --format proto or proto-json needs --submit".into(),
            ));
        }
        // workers are only for restarting at the limit, and the peak RSS
        // they restart by is read from /proc
        if j.submit.is_some() && j.max_memory_set && j.max_memory > 0 && peak_rss_mb() == 0 {
            return Err(CrateError::Usage(
                "--max-memory-size > 0 with --submit restarts workers by their peak RSS, which this platform does not report; pass --max-memory-size 0"
                    .into(),
            ));
        }
        if let Some(url) = &j.submit {
            validate_submit_endpoint(url, j.collector())?;
        }
        let mut bad = Vec::new();
        if j.check_cache_status {
            bad.push("--check-cache-status");
        }
        if j.gc_roots_dir.is_some() {
            bad.push("--gc-roots-dir");
        }
        if j.opts.constituents {
            bad.push("--constituents");
        }
        if j.opts.no_instantiate {
            bad.push("--no-instantiate");
        }
        if j.opts.show_input_drvs {
            bad.push("--show-input-drvs");
        }
        if j.apply.is_some() {
            bad.push("--apply");
        }
        if !bad.is_empty() {
            return Err(CrateError::Usage(format!(
                "proto mode (--format proto or proto-json, or --submit) is incompatible with: {}",
                bad.join(", ")
            )));
        }
        return Ok(None);
    }
    if j.opts.no_instantiate {
        let mut bad = Vec::new();
        if j.opts.show_input_drvs {
            bad.push("--show-input-drvs");
        }
        if j.check_cache_status {
            bad.push("--check-cache-status");
        }
        if j.opts.constituents {
            bad.push("--constituents");
        }
        if !bad.is_empty() {
            return Err(CrateError::Usage(format!(
                "--no-instantiate is incompatible with: {}. These features require instantiated derivations.",
                bad.join(", ")
            )));
        }
    }
    Transport::parse(&j.eval_store).map(Some).ok_or_else(|| {
        CrateError::Usage(format!(
            "--eval-store '{}': eval-jobs needs a Nix daemon: daemon, unix:///path or ssh-ng://host",
            j.eval_store
        ))
    })
}

/// `iets eval-jobs`: nix-eval-jobs's JSON lines. Worker processes
/// restarted above `--max-memory-size` (4096 MB, like nix-eval-jobs);
/// `--max-memory-size 0` is one process with no ceiling.
/// See docs/reference/commands.md.
pub fn cmd_eval_jobs(argv: &[String]) -> i32 {
    let (mut j, mut a) = parse_jobs_args(argv);
    a.no_tracing_cache = true;
    a.flake_whole = true;
    // nix-eval-jobs takes the argument as a file unless --flake says otherwise.
    a.input = match a.input.take() {
        Some(Input::Flake(s)) | Some(Input::File(s)) => Some(if j.flake {
            Input::Flake(s)
        } else {
            Input::File(s)
        }),
        other => other,
    };
    if a.input.is_none() {
        return CrateError::Usage("no expression specified".into()).report();
    }
    // nix-eval-jobs.cc: `--impure` wins, then `--flake` makes it pure, then
    // `--pure-eval`, `--option pure-eval` and nix.conf decide.
    if j.impure {
        a.pure = Some(false);
    } else if j.flake {
        a.pure = Some(true);
    } else if a.pure.is_none() {
        a.pure = Session::current()
            .nix_conf
            .get()
            .and_then(|c| c.bool("pure-eval").ok().flatten());
    }
    let transport = match check_jobs_args(&j) {
        Ok(t) => t,
        Err(e) => return e.report(),
    };
    if let Err(e) = capture_collector_sources(&mut j, &a) {
        return e.report();
    }
    let t0 = Instant::now();
    // the process model is this command's own: the collector evaluates
    // nothing itself, and a worker is one evaluator thread with no cache. WASI
    // cannot start a worker, so it is always one process.
    if j.collector() {
        if j.proto_mode() {
            // every worker's stream and the run's end carry the fingerprint and
            // source root a single process would, and the id that makes them
            // one run
            let fingerprint = match collector_fingerprint(&a, &j) {
                Ok(f) => f,
                Err(e) => return e.report(),
            };
            let meta = StreamMeta {
                eval_options_fingerprint: fingerprint,
                source_root: eval_source_root(&a),
            };
            let run_id = match new_run_id() {
                Ok(id) => id,
                Err(e) => return e.report(),
            };
            let own = ["--iets-jobs-run-id".into(), run_id_arg(&run_id)];
            let (argv, private) = worker_argv(argv, &mut j, &own);
            return jobs_proto_collector(&argv, private, a.workers, &j, meta, run_id, t0);
        }
        let (argv, private) = worker_argv(argv, &mut j, &[]);
        let transport = transport.expect("non-proto mode requires a daemon transport");
        return jobs_collector(&argv, private, a.workers, &j, &transport, t0);
    }
    let mut run = run_for(&a);
    if j.proto_mode() {
        j.opts.proto_only = true;
        // the typed payload is dropped once streamed; what it was made of
        // stays to render it again for a later read of the `.drv`
        run.cfg = run
            .cfg
            .keep_aterm(false)
            .keep_drv(true)
            .keep_drv_source(true)
            .keep_site(j.opts.provenance)
            .builds(false);
        let mut read: Vec<(usize, Vec<u8>)> = Vec::new();
        for idx in job_arg_order(&a.args) {
            if let Some(src) = j.sources.get(&idx) {
                match src.read() {
                    Ok(bytes) => read.push((idx, bytes)),
                    Err(e) => return e.report(),
                }
            }
        }
        // Store pre-read contents back into `a.args` with lossless argv byte
        // encoding so `jobs_root` does not re-read stdin or files and non-UTF-8
        // bytes survive intact. The fingerprint then sees each as the
        // `--argstr` it binds, which is what a collector passes its workers
        // for `--arg-from-stdin`.
        for (idx, bytes) in read {
            if let Some(arg) = a.args.get_mut(idx) {
                arg.1 = ArgKind::Str(argv::encode_bytes(&bytes));
            }
        }
        j.sources.clear();
        let meta = StreamMeta {
            eval_options_fingerprint: eval_options_fingerprint(
                &a,
                &run.cfg,
                j.opts,
                j.select.as_deref(),
            ),
            source_root: eval_source_root(&a),
        };
        if j.worker {
            let run = run.workers(1);
            return cli::run_parallel(run, move |ev, _| jobs_worker_proto(ev, a, &j, meta));
        }
        return cli::run_parallel(run, move |ev, _| jobs_proto(ev, a, &j, meta, t0));
    }
    let transport = transport.expect("non-proto mode requires a daemon transport");
    run.cfg = run.cfg.keep_aterm(!j.opts.no_instantiate);
    run.cfg = run.cfg.keep_site(j.opts.provenance);
    // imports build on the eval store. `--no-instantiate` is read-only, where
    // Nix refuses the import
    let mut conf = Session::current()
        .nix_conf
        .get()
        .cloned()
        .unwrap_or_default();
    if let Some(n) = &j.max_jobs {
        conf.set("max-jobs", n);
    }
    let options = match worker::Options::fields(&conf) {
        Ok(o) => o,
        Err(e) => return e.report(),
    };
    run.cfg = (run.cfg.builds(!j.opts.no_instantiate))
        .builder_transport(transport.clone())
        .builder_options(Some(options));
    if j.worker {
        let run = run.workers(1);
        return cli::run_parallel(run, move |ev, _| jobs_worker(ev, a, &j, &transport));
    }
    cli::run_parallel(run, move |ev, _| jobs_single(ev, a, &j, &transport, t0))
}

/// Evaluates the root that eval-jobs walks, and calls `jobs::configure`.
/// A file or expression root that is a function is called with the
/// `--arg`s. A flake root is not called: a `__functor` in its outputs
/// would replace the flake with its result. Then `--select` is applied.
/// The order is that of nix-eval-jobs, worker.cc:initializeRootValue.
fn jobs_root(ev: &mut Evaluator, a: EvalArgs, j: &JobsArgs) -> Result<Word, Box<Error>> {
    // CLI arguments can force a derivation before the walker is configured.
    if j.opts.provenance {
        ev.session().jobs.enable_provenance();
    }
    let cwd = cwd();
    let args = auto_args_with(ev, &a.args, &cwd, job_arg_order(&a.args), |i| {
        j.sources
            .get(&i)
            .map(Source::read)
            .transpose()
            .map_err(|e| Error::boxed(ErrorKind::Io, e.to_string(), Pos::NONE))
    })?;
    let apply = match &j.apply {
        Some(e) => Some(ev.eval_string(e, &cwd)?),
        None => None,
    };
    jobs::configure(ev, j.opts, args, apply);
    let flake = matches!(a.input, Some(Input::Flake(_)));
    let root = evaluate(
        ev,
        EvalArgs {
            args: Vec::new(),
            ..a
        },
    )?;
    let root = if flake {
        root
    } else {
        ev.auto_call(root, args)?
    };
    let Some(select) = &j.select else {
        return Ok(root);
    };
    let f = ev.eval_string(select, &cwd)?;
    let v = ev.apply(f, &[root], Pos::NONE)?;
    ev.force_attrs(
        v,
        Pos::NONE,
        "'--select' must evaluate to an attrset (the traversal root)",
    )?;
    Ok(v)
}

fn jobs_summary(j: &JobsArgs, stats: jobs::Stats, inst: Option<instantiate::Stats>, t0: Instant) {
    // the real nix-eval-jobs says nothing, so classic mode says nothing
    if j.quiet || help::command().is_none() {
        return;
    }
    let mut s = format!(
        "eval-jobs: {} jobs, {} errors, {:.3}s, {}",
        stats.jobs,
        stats.errors,
        t0.elapsed().as_secs_f64(),
        if j.max_memory > 0 {
            format!(
                "{} worker processes spawned",
                crate::session::Session::current()
                    .jobs
                    .spawned
                    .load(std::sync::atomic::Ordering::Relaxed)
            )
        } else {
            format!("peak RSS {} MB", crate::jobs::collector::peak_rss_mb())
        }
    );
    if stats.jobs + stats.errors == 0 && j.opts.chunks == 1 {
        s.push_str("\nhint: the root has no derivations");
        if !j.opts.force_recurse {
            s.push_str(
                "; a nested set counts with recurseForDerivations = true or --force-recurse",
            );
        }
    }
    if let Some(i) = inst {
        s.push_str(&format!(
            "\ninstantiate: {} batches, {} paths queried, {} added ({} MB), {} roots, {:.3}s",
            i.upload.batches,
            i.upload.queried,
            i.upload.added,
            i.upload.bytes >> 20,
            i.roots,
            i.upload.time.as_secs_f64()
        ));
    }
    render::status(&s);
}

/// The tail every role shares: the emitter's `finish` when a connection is
/// there for it, the summary line, and the exit code.
fn jobs_finish(
    emitter: &Mutex<Emitter>,
    j: &JobsArgs,
    conn: Option<&mut Connection>,
    inst: Option<instantiate::Stats>,
    t0: Instant,
) -> i32 {
    if let Some(conn) = conn
        && let Err(e) = emitter
            .lock()
            .unwrap()
            .finish(conn, j.gc_roots_dir.as_deref())
    {
        return e.report();
    }
    let mut em = emitter.lock().unwrap();
    // a full disk: the output is incomplete, which a reader must not take
    // for the whole job set
    if let Some(e) = em.failed.take() {
        return CrateError::io("cannot write to stdout", e).report();
    }
    // `| head`: the reader is gone, so the summary has nowhere to go either
    if em.closed {
        return 0;
    }
    jobs_summary(j, em.stats, inst, t0);
    if em.fatal { 1 } else { 0 }
}

/// Proto mode (`--format proto|proto-json` or `--submit URL`): delegates to
/// `crate::api::proto::run_jobs_proto` and formats the CLI status line.
fn jobs_proto(ev: &mut Evaluator, a: EvalArgs, j: &JobsArgs, meta: StreamMeta, t0: Instant) -> i32 {
    let root = match jobs_root(ev, a, j) {
        Ok(r) => r,
        Err(e) => return report(ev, &e),
    };
    let sink = match &j.submit {
        Some(url) => ProtoSinkTarget::Submit(url),
        None => ProtoSinkTarget::Stdout(j.format),
    };
    let summary = match run_jobs_proto(ev, root, sink, meta, j.opts.provenance) {
        Ok(s) => s,
        Err(e) => return e.report(),
    };
    // a reader that left early: on Unix the default SIGPIPE every command
    // keeps (`sys::tty::restore_sigpipe`) ends the process quietly before
    // this, so this is where Windows, which has no SIGPIPE, gets the same
    if summary.broken_pipe {
        return 0;
    }
    if !j.quiet && help::command().is_some() {
        if summary.pruned_nodes > 0 {
            render::status(&format!(
                "eval-jobs {}: {} targets, {} build nodes ({} pruned), {} sources, {} errors, {:.3}s",
                summary.kind,
                summary.targets,
                summary.build_nodes,
                summary.pruned_nodes,
                summary.source_nodes,
                summary.errors,
                t0.elapsed().as_secs_f64()
            ));
        } else {
            render::status(&format!(
                "eval-jobs {}: {} targets, {} build nodes, {} sources, {} errors, {:.3}s",
                summary.kind,
                summary.targets,
                summary.build_nodes,
                summary.source_nodes,
                summary.errors,
                t0.elapsed().as_secs_f64()
            ));
        }
    }
    if summary.saw_fatal { 1 } else { 0 }
}

/// Worker process for `--submit URL --max-memory-size N`: streams assigned
/// jobs and errors over its own `Submit` RPC and exits on restart or EOF.
fn jobs_worker_proto(ev: &mut Evaluator, a: EvalArgs, j: &JobsArgs, meta: StreamMeta) -> i32 {
    let out: Out = Arc::new(Mutex::new(Box::new(io::stdout())));
    let root = match jobs_root(ev, a, j) {
        Ok(r) => r,
        Err(e) => return worker_error(&out, jobs::error_report(ev, &e)),
    };
    if ignored::nix_config_was_seen() {
        write_out(&out, MSG_NIX_CONFIG.as_bytes());
    }
    let endpoint = j
        .submit
        .as_deref()
        .expect("proto worker requires --submit URL");
    match run_jobs_proto_worker(
        ev,
        root,
        endpoint,
        meta,
        j.run_id.clone(),
        j.opts.provenance,
        j.max_memory,
        &out,
    ) {
        Ok(()) => 0,
        Err(e) => worker_error(&out, e.to_report()),
    }
}

/// The fingerprint a `--submit` collector's workers compute: each file or
/// stdin binding as the string it reads, as [`cmd_eval_jobs`] puts it into
/// the arguments before hashing.
fn collector_fingerprint(a: &EvalArgs, j: &JobsArgs) -> error::Result<Vec<u8>> {
    let mut a = a.clone();
    for idx in job_arg_order(&a.args) {
        let value = match j.sources.get(&idx) {
            Some(Source::Stdin { contents, .. }) => contents.clone(),
            Some(src @ Source::File { .. }) => argv::encode_bytes(&src.read()?),
            None => continue,
        };
        if let Some(arg) = a.args.get_mut(idx) {
            arg.1 = ArgKind::Str(value);
        }
    }
    // proto mode builds nothing during evaluation, in every worker
    let cfg = run_for(&a).cfg.builds(false);
    Ok(eval_options_fingerprint(
        &a,
        &cfg,
        j.opts,
        j.select.as_deref(),
    ))
}

/// Collector coordinator for `--submit URL --max-memory-size N`: drives worker
/// processes that submit directly to `--submit URL`, recycling workers whose
/// peak RSS crosses `--max-memory-size`. Each worker's stream is one part of
/// the run `run_id`; once they all closed, one more stream ends the run and
/// says whether it is complete.
fn jobs_proto_collector(
    argv: &[String],
    private: bool,
    workers: usize,
    j: &JobsArgs,
    meta: StreamMeta,
    run_id: Vec<u8>,
    t0: Instant,
) -> i32 {
    let stats = Arc::new(Mutex::new((0u64, false)));
    let st = stats.clone();
    let sink: Sink = Arc::new(Mutex::new(Box::new(move |line: Line| {
        if let Line::Error(err) = line {
            let mut g = st.lock().unwrap();
            g.0 += 1;
            if err.fatal {
                g.1 = true;
            }
        }
    })));
    let outcome = run_collector(argv, private, workers, sink);
    let (lines, saw_fatal) = *stats.lock().unwrap();
    // the error lines, and the targets a worker's stream could not send
    let errors = lines + outcome.submit_errors;
    let endpoint = j.submit.as_deref().expect("a proto collector submits");
    let ended = end_jobs_proto_run(
        endpoint,
        meta,
        run_id,
        outcome.submit_parts,
        outcome.result.is_ok() && !saw_fatal,
    );
    if let Err(e) = outcome.result {
        if let Err(f) = ended {
            f.report();
        }
        return e.report();
    }
    if let Err(e) = ended {
        return e.report();
    }
    if !j.quiet && help::command().is_some() {
        let spawned = Session::current().jobs.spawned.load(Ordering::Relaxed);
        render::status(&format!(
            "eval-jobs submit: {spawned} worker processes spawned, {errors} errors, {:.3}s",
            t0.elapsed().as_secs_f64()
        ));
    }
    if saw_fatal { 1 } else { 0 }
}

/// One process: the walk on the main fiber, instantiation and cache
/// status on a thread beside it, constituents at the end.
fn jobs_single(
    ev: &mut Evaluator,
    a: EvalArgs,
    j: &JobsArgs,
    transport: &Transport,
    t0: Instant,
) -> i32 {
    let root = match jobs_root(ev, a, j) {
        Ok(r) => r,
        Err(e) => return report(ev, &e),
    };
    let stdout = Box::new(BufWriter::new(io::stdout()));
    let emitter = Arc::new(Mutex::new(Emitter::new(stdout, j.opts.constituents)));
    let mut inst_stats = None;
    let mut conn = None;
    if j.opts.no_instantiate {
        let em = emitter.clone();
        if let Err(e) = jobs::run(ev, root, &mut |line| em.lock().unwrap().emit(line)) {
            return report(ev, &e);
        }
        if ev.session().settings().stats >= 1 {
            ev.print_stats();
        }
    } else {
        let setup = Store::open(
            transport,
            j.gc_roots_dir.clone(),
            ev.drv.drvs.clone(),
            ev.known.clone(),
        )
        .and_then(|store| {
            let resolver = if j.check_cache_status {
                Some(Resolver::open(transport)?)
            } else {
                None
            };
            Ok((store, resolver))
        });
        let (store, mut resolver) = match setup {
            Ok(s) => s,
            Err(e) => return e.report(),
        };
        let em = emitter.clone();
        let inst = Instantiator::start(
            store,
            Box::new(move |mut lines| {
                if let Some(r) = &mut resolver {
                    r.resolve(&mut lines)?;
                }
                let mut e = em.lock().unwrap();
                for l in lines {
                    e.emit(l);
                }
                Ok(())
            }),
        );
        let walked = jobs::run(ev, root, &mut |line| inst.push(line));
        let store = inst.finish();
        if let Err(e) = walked {
            return report(ev, &e);
        }
        let store = match store {
            Ok(r) => r,
            Err(e) => return e.report(),
        };
        inst_stats = Some(store.stats);
        conn = Some(store.into_connection());
    }
    jobs_finish(&emitter, j, conn.as_mut(), inst_stats, t0)
}

fn worker_error(out: &Out, r: log::Report) -> i32 {
    let (msg, code) = (r.text(), r.emit());
    write_out(
        out,
        &format!(
            "{{\"error\":{}}}",
            String::from_utf8_lossy(&crate::jobs::line::json_str(&msg))
        )
        .into_bytes(),
    );
    code
}

/// A worker process under `--max-memory-size`: the root once, then
/// `do` requests from the collector until `exit` or the limit.
fn jobs_worker(ev: &mut Evaluator, a: EvalArgs, j: &JobsArgs, transport: &Transport) -> i32 {
    let out: Out = Arc::new(Mutex::new(Box::new(io::stdout())));
    let root = match jobs_root(ev, a, j) {
        Ok(r) => r,
        Err(e) => return worker_error(&out, jobs::error_report(ev, &e)),
    };
    if ignored::nix_config_was_seen() {
        write_out(&out, MSG_NIX_CONFIG.as_bytes());
    }
    let inst = if j.opts.no_instantiate {
        None
    } else {
        match Store::open(
            transport,
            j.gc_roots_dir.clone(),
            ev.drv.drvs.clone(),
            ev.known.clone(),
        ) {
            Ok(store) => {
                let o = out.clone();
                Some(Instantiator::start(
                    store,
                    Box::new(move |lines| {
                        for l in lines {
                            write_out(&o, &l.render());
                        }
                        Ok(())
                    }),
                ))
            }
            Err(e) => return worker_error(&out, e.to_report()),
        }
    };
    match run_worker(ev, root, inst, j.max_memory, &out) {
        Ok(()) => 0,
        Err(e) => worker_error(&out, e.to_report()),
    }
}

/// The main process under `--max-memory-size`: collector threads drive
/// the worker processes; cache status and constituents run here.
fn jobs_collector(
    argv: &[String],
    private: bool,
    workers: usize,
    j: &JobsArgs,
    transport: &Transport,
    t0: Instant,
) -> i32 {
    let stdout = Box::new(BufWriter::new(io::stdout()));
    let emitter = Arc::new(Mutex::new(Emitter::new(stdout, j.opts.constituents)));
    let (tx, rx) = channel::<Line>();
    let resolver_thread = if j.check_cache_status {
        let mut resolver = match Resolver::open(transport) {
            Ok(r) => r,
            Err(e) => return e.report(),
        };
        let em = emitter.clone();
        let abort = Arc::new(AtomicBool::new(false));
        let cancelled = abort.clone();
        Some((
            abort,
            Builder::new()
                .name("cache-status".into())
                .stack_size(64 << 20)
                .spawn(session::bind(move || -> error::Result<()> {
                    while let Ok(first) = rx.recv() {
                        let mut batch = vec![first];
                        while let Ok(l) = rx.try_recv() {
                            batch.push(l);
                        }
                        if cancelled.load(Ordering::Relaxed) {
                            break;
                        }
                        resolver.resolve(&mut batch)?;
                        let mut e = em.lock().unwrap();
                        for l in batch {
                            e.emit(l);
                        }
                    }
                    Ok(())
                }))
                .expect("spawn cache-status thread"),
        ))
    } else {
        drop(rx);
        None
    };
    let sink: Sink = {
        let em = emitter.clone();
        let tx = resolver_thread.is_some().then_some(tx);
        Arc::new(Mutex::new(Box::new(move |line: Line| match &tx {
            Some(tx) => {
                let _ = tx.send(line);
            }
            None => em.lock().unwrap().emit(line),
        })))
    };
    // a JSON worker has no stream to count errors in
    let collected = run_collector(argv, private, workers, sink).result;
    let resolved = resolver_thread.map_or(Ok(()), |(abort, handle)| {
        if collected.is_err() {
            abort.store(true, Ordering::Relaxed);
        }
        handle
            .join()
            .map_err(|_| CrateError::Protocol("cache-status thread panicked".into()))?
    });
    if let Err(e) = collected.and(resolved) {
        return e.report();
    }
    let mut conn = None;
    if j.opts.constituents {
        match Connection::open(transport, &mut |_| {}) {
            Ok(c) => conn = Some(c),
            Err(e) => return e.report(),
        }
    }
    jobs_finish(&emitter, j, conn.as_mut(), None, t0)
}
