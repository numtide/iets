//! `iets eval-jobs`: flags, the three process roles, and the summary.

use crate::api::{ArgKind, auto_args_with, last_auto_args};
use crate::session::exit;

use crate::cli::help::{self, arg_error};
use crate::cli::{self, EvalArgs, Input, abs_path, cwd, evaluate, render, report, run_for};
use crate::config::Config;
use crate::error::{self, Error as CrateError};
use crate::eval::{Error, ErrorKind, Evaluator, Pos};
use crate::jobs::cache::Resolver;
use crate::jobs::collector::{MSG_NIX_CONFIG, Out, Sink, run_collector, run_worker, write_out};
use crate::jobs::emit::Emitter;
use crate::jobs::instantiate::{self, Instantiator, Store};
use crate::jobs::proto::{ProtoStream, written};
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
    /// File and stdin bindings, indexed by their position among all auto arguments.
    sources: BTreeMap<usize, Source>,
    worker: bool,
    /// `--format proto`. Runs in one process, because the node handles have to
    /// be unique across the stream.
    proto: bool,
    flake: bool,
    /// `--max-jobs`: caps the builds of imports.
    max_jobs: Option<String>,
    /// Its own flag, not `EvalArgs::pure`: nix-eval-jobs.cc lets it beat `--flake`.
    impure: bool,
    quiet: bool,
}

enum Source {
    File(String),
    Stdin { flag: usize, contents: String },
}

impl Source {
    fn read(&self) -> error::Result<Vec<u8>> {
        match self {
            Self::File(path) => fs::read(argv::os(path))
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
    fn collector(&self) -> bool {
        !self.worker && self.max_memory > 0 && !cfg!(target_os = "wasi")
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
        },
        check_cache_status: false,
        gc_roots_dir: None,
        eval_store: "daemon".into(),
        apply: None,
        select: None,
        max_memory: 0,
        sources: BTreeMap::new(),
        worker: false,
        proto: false,
        flake: false,
        max_jobs: None,
        impure: false,
        quiet: false,
    };
    let mut max_memory = None;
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
            "--max-memory-size" => max_memory = Some(num(next())),
            "--format" => {
                j.proto = match next().as_str() {
                    "json" => false,
                    "proto" => true,
                    v => arg_error(format!("--format wants json or proto, got '{v}'")),
                }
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
            "--verbose" | "--debug" => ignored::flag(s, ignored::ONE_LOG_LEVEL),
            "--override-input" | "--override-flake" => unsupported(
                s,
                "iets evaluates locked flakes only; an override makes the lock file incomplete",
            ),
            "--repair" => unsupported(s, "iets does not write or repair store paths"),
            "--arg-from-file" | "--arg-from-stdin" => {
                let name = next();
                let source = if s == "--arg-from-file" {
                    Source::File(next())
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
    if j.proto {
        j.opts.no_instantiate = true;
        if max_memory.is_some_and(|mb| mb > 0) {
            arg_error("--format proto runs in one process, so it takes no --max-memory-size");
        }
        if j.apply.is_some() {
            arg_error("--format proto has no place for the result of --apply");
        }
    }
    j.max_memory = max_memory.unwrap_or(if j.proto { 0 } else { DEFAULT_MAX_MEMORY_MB });
    Config::load_native(&overrides).unwrap_or_else(|e| exit(e.report()));
    // Only the collector owns the original stdin. Its restarted workers
    // get the captured value and open their own file operands.
    if j.collector()
        && j.sources
            .values()
            .any(|src| matches!(src, Source::Stdin { .. }))
    {
        for i in job_arg_order(&a.args) {
            if let Some(Source::Stdin { contents, .. }) = j.sources.get_mut(&i) {
                let bytes = read_stdin().unwrap_or_else(|e| exit(e.report()));
                *contents = argv::encode_bytes(&bytes);
            }
        }
    }
    (j, a)
}

/// A worker process's arguments: `argv` with each parsed `--arg-from-stdin`
/// replaced by the `--argstr` the main process read for it. A worker's
/// stdin is the collector's pipe, so it cannot read the value itself.
fn worker_argv(argv: &[String], j: &mut JobsArgs) -> Vec<String> {
    // `--iets-option` left `argv` before this command saw it, and a worker
    // reads its own settings, so the triples go back on here
    let mut out: Vec<String> = Session::current().settings().option_argv();
    // The collector already extracted every global option. Its captured stdin
    // can contain exactly "--iets-option", which must reach the worker as data.
    out.push("--".to_string());
    let mut start = 0;
    for source in j.sources.values_mut() {
        let Source::Stdin { flag, contents } = source else {
            continue;
        };
        let flag = *flag;
        out.extend_from_slice(&argv[start..flag]);
        out.extend([
            "--argstr".to_string(),
            argv[flag + 1].clone(),
            mem::take(contents),
        ]);
        start = flag + 2;
    }
    out.extend_from_slice(&argv[start..]);
    out
}

/// nix-eval-jobs.cc:validateIncompatibleFlags.
fn check_jobs_args(j: &JobsArgs) -> error::Result<Transport> {
    if j.opts.chunk >= j.opts.chunks {
        return Err(CrateError::Usage("--chunk must be below --chunks".into()));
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
                "{} is incompatible with: {}. These features require instantiated derivations.",
                if j.proto {
                    "--format proto"
                } else {
                    "--no-instantiate"
                },
                bad.join(", ")
            )));
        }
    }
    Transport::parse(&j.eval_store).ok_or_else(|| {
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
    let t0 = Instant::now();
    // the process model is this command's own: the collector evaluates
    // nothing itself, and a worker is one evaluator thread with no cache. WASI
    // cannot start a worker, so it is always one process.
    if j.collector() {
        let argv = worker_argv(argv, &mut j);
        return jobs_collector(&argv, a.workers, &j, &transport, t0);
    }
    let mut run = run_for(&a);
    run.cfg = run.cfg.keep_aterm(!j.opts.no_instantiate || j.proto);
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
    if j.proto {
        return cli::run_parallel(run, move |ev, _| jobs_proto(ev, a, &j, t0));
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

/// Evaluates the jobs for `--format proto`.
fn jobs_proto(ev: &mut Evaluator, a: EvalArgs, j: &JobsArgs, t0: Instant) -> i32 {
    let root = match jobs_root(ev, a, j) {
        Ok(r) => r,
        Err(e) => return report(ev, &e),
    };
    let mut stats = jobs::Stats::default();
    let mut code = 0;
    let streamed = ProtoStream::new(ev, BufWriter::new(io::stdout())).and_then(|mut out| {
        // The walk goes on after a failed write, to still report its errors.
        let mut sent = Ok(());
        let walked = jobs::run(ev, root, &mut |line| {
            if matches!(&line, Line::Error(e) if e.fatal) {
                code = 1;
            }
            if sent.is_ok() {
                sent = out.line(line);
            }
        });
        if let Err(e) = walked {
            code = report(ev, &e);
            if sent.is_ok() {
                sent = out.error(Vec::new(), e.msg.to_string(), true);
            }
        }
        stats.jobs = out.summary().targets;
        stats.errors = out.summary().errors;
        sent?;
        out.finish()
    });
    if let Err(e) = written(streamed) {
        return e.report();
    }
    if ev.session().settings().stats >= 1 {
        ev.print_stats();
    }
    jobs_summary(j, stats, None, t0);
    code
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
    let collected = run_collector(argv, workers, sink);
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
