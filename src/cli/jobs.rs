//! `iets eval-jobs`: flags, the three process roles, and the summary.

use crate::api::{ArgKind, abs_pathbuf, auto_args_with, last_auto_args};
use crate::session::exit;

use crate::cli::help::{self, arg_error};
use crate::cli::{self, EvalArgs, Input, cwd, evaluate, render, report, run_for};
use crate::config::Config;
use crate::error::{self, Error as CrateError};
use crate::eval::{Error, ErrorKind, Evaluator, Pos};
use crate::jobs::cache::Resolver;
use crate::jobs::collector::{
    MSG_NIX_CONFIG, Out, ReadSetMode, Sink, WorkerOutput, run_collector, run_worker, write_out,
    write_settled,
};
use crate::jobs::emit::Emitter;
use crate::jobs::instantiate::{self, Instantiator, Store};
use crate::jobs::submit::{ReadSet, RunId, SubmitEndpoint, Submitter, submit_run_end};
use crate::jobs::trace_handoff::{
    self, CachedJobs, CachedSubmit, Handoff, KeyFields, SharedTables, capture,
};
use crate::jobs::{self, Line, Opts};
use crate::remote::worker::{self, Connection, Transport};
use crate::runtime::Word;
use crate::session::{self, Session};
use crate::sys::tmp;
use crate::{argv, config, ignored, log};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread::Builder;
use std::time::Instant;
use tempfile::TempDir;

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
    /// File and stdin bindings, indexed by their position among all auto
    /// arguments, with what this process read for each.
    sources: BTreeMap<usize, Binding>,
    worker: bool,
    /// Internal directory where workers hand off their read sets to the collector.
    trace_dir: Option<PathBuf>,
    /// The run keeps the drv, source and fetched tables, to upload with or
    /// for `--dump-drvs`; set once that flag is known.
    tables: bool,
    /// `--submit URL`: stream the job set and derivation graph over ConnectRPC.
    submit: Option<String>,
    /// `--submit-read-set`: include `ReadSetBatch` events on `--submit` streams.
    submit_read_set: bool,
    /// Shared 16-byte run id (hex) passed from the collector to `--submit` workers.
    submit_run_id: Option<String>,
    flake: bool,
    /// `--max-jobs`: caps the builds of imports.
    max_jobs: Option<String>,
    /// Its own flag, not `EvalArgs::pure`: nix-eval-jobs.cc lets it beat `--flake`.
    impure: bool,
    quiet: bool,
}

/// An `--arg-from-file NAME PATH` or `--arg-from-stdin NAME` at argv index
/// `flag`, and once read, its bytes or why they could not be read.
struct Binding {
    flag: usize,
    source: Source,
    read: Option<Result<Vec<u8>, String>>,
}

enum Source {
    File(String),
    Stdin,
}

impl Source {
    fn read(&self) -> error::Result<Vec<u8>> {
        match self {
            Self::File(path) => fs::read(argv::os(path))
                .map_err(|e| CrateError::io(format!("cannot read '{path}'"), e)),
            Self::Stdin => read_stdin(),
        }
    }

    /// The operands after its flag: the name, and a file's path.
    fn operands(&self) -> usize {
        match self {
            Self::File(_) => 2,
            Self::Stdin => 1,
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
        max_memory: DEFAULT_MAX_MEMORY_MB,
        sources: BTreeMap::new(),
        worker: false,
        trace_dir: None,
        tables: false,
        submit: None,
        submit_read_set: false,
        submit_run_id: None,
        flake: false,
        max_jobs: None,
        impure: false,
        quiet: false,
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
            "--max-memory-size" => j.max_memory = num(next()),
            "--submit" => j.submit = Some(next()),
            "--submit-read-set" => j.submit_read_set = true,
            "--apply" => j.apply = Some(next()),
            "--select" => j.select = Some(next()),
            "--gc-roots-dir" => j.gc_roots_dir = Some(abs_pathbuf(&next(), &cwd())),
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
            "--iets-jobs-trace-dir" => j.trace_dir = Some(PathBuf::from(argv::os(&next()))),
            "--iets-submit-run-id" => j.submit_run_id = Some(next()),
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
                    Source::Stdin
                };
                let read = None;
                j.sources
                    .insert(f.args.len(), Binding { flag, source, read });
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
    if j.submit.is_some() {
        j.opts.no_instantiate = true;
        // Every `BuildNode` already carries `input_builds`, so keep one cache key.
        j.opts.show_input_drvs = false;
    } else if j.submit_read_set {
        arg_error("--submit-read-set requires --submit");
    }
    Config::load_native(&overrides).unwrap_or_else(|e| exit(e.report()));
    (j, a)
}

/// Reads the file and stdin bindings: before the cache lookup, as the key holds
/// the bytes, and in the order Nix visits the bindings. A file that cannot be
/// read fails the run only when evaluation reaches its binding, as in Nix.
fn read_sources(j: &mut JobsArgs, a: &mut EvalArgs) {
    let collector = j.collector();
    for i in job_arg_order(&a.args) {
        let Some(b) = j.sources.get_mut(&i) else {
            continue;
        };
        let read = match b.source.read() {
            Ok(bytes) => {
                a.args[i].1 = ArgKind::Str(argv::encode_bytes(&bytes));
                Ok(bytes)
            }
            // only the collector owns the original stdin
            Err(e) if collector && matches!(b.source, Source::Stdin) => exit(e.report()),
            Err(e) => Err(e.to_string()),
        };
        b.read = Some(read);
    }
    // the key would hold no bytes for a binding that could not be read, and
    // the run fails on it
    if j.sources.values().any(|b| matches!(b.read, Some(Err(_)))) {
        a.no_tracing_cache = true;
    }
}

/// A worker's arguments, and the directory they name, which must outlive every
/// worker. The purity and the argument values are the ones this process keyed
/// the cache on: a worker that read nix.conf or a file again could disagree.
/// Values go through files, as one can be too long for argv.
fn worker_argv(
    argv: &[String],
    j: &JobsArgs,
    pure: bool,
) -> io::Result<(Vec<String>, Option<TempDir>)> {
    // `--iets-option` left `argv` before this command saw it, and a worker
    // reads its own settings, so the triples go back on here
    let mut out: Vec<String> = Session::current().settings().option_argv();
    // The collector already extracted every global option. An operand, such as
    // an `--argstr` value, can be exactly "--iets-option", which must reach the
    // worker as data.
    out.push("--".to_string());
    // `--impure` beats every other source and `--pure-eval` every source but
    // it, so either one alone gives the worker this process's purity
    out.push(if pure { "--pure-eval" } else { "--impure" }.into());
    // the values may be secrets: a directory no other user can enter, and
    // files mode 0600 from their creation
    let read = || {
        j.sources.values().filter_map(|b| match &b.read {
            Some(Ok(bytes)) => Some((b, bytes)),
            _ => None,
        })
    };
    let snapshots = match read().next() {
        None => None,
        Some(_) => Some(tmp::private_tempdir("iets-args-")?),
    };
    let mut start = 0;
    for (k, (b, bytes)) in read().enumerate() {
        let dir = snapshots.as_ref().expect("made for a read argument");
        let snapshot = dir.path().join(format!("arg-{k}"));
        tmp::replace(&snapshot, |f| f.write_all(bytes))?;
        out.extend_from_slice(&argv[start..b.flag]);
        out.extend([
            "--arg-from-file".to_string(),
            argv[b.flag + 1].clone(),
            argv::encode(snapshot.into_os_string()),
        ]);
        start = b.flag + 1 + b.source.operands();
    }
    out.extend_from_slice(&argv[start..]);
    Ok((out, snapshots))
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
                if j.submit.is_some() {
                    "--submit"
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
    let submit_endpoint = match j.submit.as_deref().map(SubmitEndpoint::parse).transpose() {
        Ok(ep) => ep,
        Err(e) => return e.report(),
    };
    let submit_run_id = match j.submit_run_id.as_deref().map(RunId::parse_hex).transpose() {
        Ok(id) => id,
        Err(e) => return e.report(),
    };
    // after the checks, as stdin can block
    read_sources(&mut j, &mut a);
    let t0 = Instant::now();
    // WASI cannot start a worker, so it is always one process.
    let has_worker_stats = j.max_memory > 0 && !cfg!(target_os = "wasi");
    j.tables = !j.opts.no_instantiate || j.submit.is_some() || a.dump_drvs.is_some();
    let key = |k: &mut _| {
        KeyFields {
            opts: j.opts,
            flake: j.flake,
            worker_stats: has_worker_stats,
            tables: j.tables,
            apply: j.apply.as_deref(),
            select: j.select.as_deref(),
        }
        .add_to(k)
    };
    // the upload and an entry's tables read the ATerm text after evaluation;
    // `--submit` keeps the typed `Derivation` via `keep_drv` and renders ATerm
    // on demand when writing a cache entry.
    let keep_aterm =
        |cached: bool| !j.opts.no_instantiate || (j.tables && cached && j.submit.is_none());
    let mut run = run_for(&a);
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
        // the collector's cache, for its store: the worker records what it
        // reads keyed as the collector validates it, and hands it over
        if j.trace_dir.is_some() {
            run = run.cached_with(&a, "eval-jobs", key);
        }
        run.cfg = run
            .cfg
            .keep_aterm(keep_aterm(run.cache.is_some()))
            .keep_drv(j.submit.is_some())
            .trace(j.submit_read_set);
        let run = run.workers(1);
        return cli::run_parallel(run, move |ev, cache| {
            jobs_worker(
                ev,
                a,
                &j,
                &transport,
                cache.map(|c| c.key),
                submit_endpoint.map(|ep| (ep, submit_run_id)),
            )
        });
    }
    let mut run = run.cached_with(&a, "eval-jobs", key);
    run.cfg = run
        .cfg
        .keep_aterm(keep_aterm(run.cache.is_some()))
        .keep_drv(j.submit.is_some())
        .trace(j.submit_read_set);
    let j = Arc::new(j);
    if has_worker_stats {
        // what the workers evaluate on, so the reservation a hit checks
        run = run.workers(1);
    }
    let want_read_set = j.submit_read_set;
    if let Some(endpoint) = submit_endpoint.as_ref()
        && let Some((cached, read_set)) = run.hit(|c| {
            let jobs = trace_handoff::cached_submit(c)?;
            let rs = want_read_set.then(|| {
                c.read_readset()
                    .map_or(ReadSet::Incomplete, ReadSet::Complete)
            });
            Some((jobs, rs))
        })
    {
        if !has_worker_stats {
            run.cfg.prefetch_search_path();
        }
        let dump_drvs = a.dump_drvs.as_deref().map(|d| PathBuf::from(argv::os(d)));
        return replay_cached_submit(
            cached,
            &j,
            dump_drvs.as_deref(),
            endpoint.clone(),
            (run.cfg.is_pure(), run.cfg.is_restrict_eval()),
            read_set,
            t0,
        );
    }
    if submit_endpoint.is_none()
        && let Some(cached) = run.hit(|c| trace_handoff::cached_jobs(c, j.tables))
    {
        // what a one-process miss starts as it builds its evaluator; a
        // collector's evaluators are its workers, in processes of their own
        if !has_worker_stats {
            run.cfg.prefetch_search_path();
        }
        // in CLI argument encoding, as a fresh run's `EvalArgs` decodes it
        let dump_drvs = a.dump_drvs.as_deref().map(|d| PathBuf::from(argv::os(d)));
        return replay_cached_jobs(cached, &j, dump_drvs.as_deref(), &transport, t0);
    }
    if j.collector() {
        let handoff = run.cache.and_then(Handoff::new);
        // the snapshots stay until the last worker, restarts included, read them
        let (worker_args, _snapshots) = match worker_argv(argv, &j, run.cfg.is_pure()) {
            Ok(w) => w,
            Err(e) => {
                return CrateError::io("cannot keep the argument values for the workers", e)
                    .report();
            }
        };
        if let Some(endpoint) = submit_endpoint {
            return jobs_submit_collector(&worker_args, a.workers, &j, &endpoint, handoff, t0);
        }
        return jobs_collector(&worker_args, a.workers, &j, &transport, handoff, t0);
    }
    let before = run.cfg.configured_session().log.diagnostic_lines();
    let jobs = j.clone();
    let (finished, entry, out) = cli::run_parallel(run, move |ev, cache| {
        let entry = cache.map(|mut c| {
            c.release_read();
            (c, ev.recorder(jobs.tables).since(before))
        });
        let capture_out = entry.is_some();
        let (finished, out) = match submit_endpoint {
            Some(endpoint) => jobs_submit(ev, a, &jobs, endpoint, capture_out),
            None => jobs_single(ev, a, &jobs, &transport, capture_out),
        };
        (finished, entry, out)
    });
    // before the summary, which is a diagnostic line to the cache
    if finished.cacheable()
        && let (Some((cache, recorder)), Some(out)) = (entry, out)
    {
        cache.write(recorder.finish(), &out);
    }
    finished.summarize(&j, t0)
}

/// A hit: the cached lines, instantiated and resolved again against the
/// daemon when the run instantiates, and the `--dump-drvs` files written
/// from the tables.
fn replay_cached_jobs(
    cached: CachedJobs,
    j: &JobsArgs,
    dump_drvs: Option<&Path>,
    transport: &Transport,
    t0: Instant,
) -> i32 {
    let CachedJobs { lines, tables } = cached;
    if let (Some(t), Some(dir)) = (&tables, dump_drvs)
        && let Err(e) = trace_handoff::dump_cached(t, dir)
    {
        return e.report();
    }
    let stdout = Box::new(BufWriter::new(io::stdout()));
    let emitter = Arc::new(Mutex::new(Emitter::new(stdout, j.opts.constituents)));
    let tables = tables.filter(|_| !j.opts.no_instantiate);
    let finished = match tables.map(trace_handoff::tables_to_shared) {
        Some(tables) => {
            let inst = match start_instantiator(transport, j, tables, &emitter) {
                Ok(i) => i,
                Err(e) => return e.report(),
            };
            for line in lines {
                inst.push(line);
            }
            let store = match inst.finish() {
                Ok(s) => s,
                Err(e) => return e.report(),
            };
            let stats = store.stats;
            jobs_finish(&emitter, j, Some(&mut store.into_connection()), Some(stats))
        }
        None => {
            let mut em = emitter.lock().unwrap();
            for line in lines {
                em.emit(line);
            }
            drop(em);
            jobs_finish(&emitter, j, None, None)
        }
    };
    finished.summarize(j, t0)
}

/// A `--submit` hit: streams the cached job lines and tables in one `Submit`
/// call with live node negotiation, starting no workers.
fn replay_cached_submit(
    cached: CachedSubmit,
    j: &JobsArgs,
    dump_drvs: Option<&Path>,
    endpoint: SubmitEndpoint,
    (pure, restrict_eval): (bool, bool),
    read_set: Option<ReadSet>,
    t0: Instant,
) -> i32 {
    let CachedSubmit { lines, tables } = cached;
    if let Some(dir) = dump_drvs
        && let Err(e) = trace_handoff::dump_lazy(&tables, dir)
    {
        return e.report();
    }
    let submitter = match Submitter::start_from_tables(tables, pure, restrict_eval, endpoint) {
        Ok(s) => s,
        Err(e) => return e.report(),
    };
    let mut code = 0;
    for line in lines {
        if matches!(&line, Line::Error(e) if e.fatal) {
            code = 1;
        }
        submitter.push(line);
    }
    if let Some(rs) = read_set {
        submitter.read_set(rs);
    }
    let submitted = match submitter.finish() {
        Ok(s) => s,
        Err(e) => return e.report(),
    };
    let stats = jobs::Stats {
        jobs: submitted.targets,
        errors: submitted.errors,
    };
    jobs_summary(j, stats, None, t0);
    code
}

/// Instantiation on a thread beside the walk: each batch is resolved for
/// `--check-cache-status`, then emitted.
fn start_instantiator(
    transport: &Transport,
    j: &JobsArgs,
    (drvs, known): SharedTables,
    emitter: &Arc<Mutex<Emitter>>,
) -> error::Result<Instantiator> {
    let store = Store::open(transport, j.gc_roots_dir.clone(), drvs, known)?;
    let mut resolver = if j.check_cache_status {
        Some(Resolver::open(transport)?)
    } else {
        None
    };
    let em = emitter.clone();
    Ok(Instantiator::start(
        store,
        Box::new(move |mut batch| {
            if let Some(r) = &mut resolver {
                r.resolve(&mut batch)?;
            }
            let mut e = em.lock().unwrap();
            for l in batch {
                e.emit(l);
            }
            Ok(())
        }),
    ))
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
    // each binding read is its `--argstr` already
    let args = auto_args_with(ev, &a.args, &cwd, job_arg_order(&a.args), |i| {
        match j.sources.get(&i).and_then(|b| b.read.as_ref()) {
            Some(Err(e)) => Err(Error::boxed(ErrorKind::Io, e.clone(), Pos::NONE)),
            _ => Ok(None),
        }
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

/// How a role's output ended: its exit code, and what the summary reports.
struct Finished {
    code: i32,
    /// `None` when stdout failed or its reader is gone: no summary then.
    stats: Option<jobs::Stats>,
    inst: Option<instantiate::Stats>,
}

impl Finished {
    fn failed(code: i32) -> Finished {
        Finished {
            code,
            stats: None,
            inst: None,
        }
    }

    /// The whole output was written, with a reader for it to the end, and
    /// every job evaluated: what a tracing-cache entry may keep.
    fn cacheable(&self) -> bool {
        self.code == 0 && self.stats.is_some_and(|s| s.errors == 0)
    }

    /// Prints the summary line, when there is a reader for it; the exit code.
    fn summarize(self, j: &JobsArgs, t0: Instant) -> i32 {
        if let Some(stats) = self.stats {
            jobs_summary(j, stats, self.inst, t0);
        }
        self.code
    }
}

/// The tail every role shares: the emitter's `finish` when a connection is
/// there for it, and the exit code.
fn jobs_finish(
    emitter: &Mutex<Emitter>,
    j: &JobsArgs,
    conn: Option<&mut Connection>,
    inst: Option<instantiate::Stats>,
) -> Finished {
    if let Some(conn) = conn
        && let Err(e) = emitter
            .lock()
            .unwrap()
            .finish(conn, j.gc_roots_dir.as_deref())
    {
        return Finished::failed(e.report());
    }
    let mut em = emitter.lock().unwrap();
    // a full disk: the output is incomplete, which a reader must not take
    // for the whole job set
    if let Some(e) = em.failed.take() {
        return Finished::failed(CrateError::io("cannot write to stdout", e).report());
    }
    // `| head`: the reader is gone, so the summary has nowhere to go either
    if em.closed {
        return Finished::failed(0);
    }
    Finished {
        code: if em.fatal { 1 } else { 0 },
        stats: Some(em.stats),
        inst,
    }
}

/// One process: the walk on the main fiber, instantiation and cache
/// status on a thread beside it, constituents at the end. With
/// `capture_out`, the output too, for the tracing cache (`None` once a job
/// failed).
fn jobs_single(
    ev: &mut Evaluator,
    a: EvalArgs,
    j: &JobsArgs,
    transport: &Transport,
    capture_out: bool,
) -> (Finished, Option<Vec<u8>>) {
    let mut out = capture_out.then(Vec::new);
    let root = match jobs_root(ev, a, j) {
        Ok(r) => r,
        Err(e) => return (Finished::failed(report(ev, &e)), None),
    };
    let stdout = Box::new(BufWriter::new(io::stdout()));
    let emitter = Arc::new(Mutex::new(Emitter::new(stdout, j.opts.constituents)));
    let mut inst_stats = None;
    let mut conn = None;
    if j.opts.no_instantiate {
        let em = emitter.clone();
        if let Err(e) = jobs::run(ev, root, &mut |line| {
            capture(&mut out, &line);
            em.lock().unwrap().emit(line);
        }) {
            return (Finished::failed(report(ev, &e)), None);
        }
        if ev.session().settings().stats >= 1 {
            ev.print_stats();
        }
    } else {
        let tables = (ev.drv.drvs.clone(), ev.known.clone());
        let inst = match start_instantiator(transport, j, tables, &emitter) {
            Ok(i) => i,
            Err(e) => return (Finished::failed(e.report()), None),
        };
        let walked = jobs::run(ev, root, &mut |line| {
            capture(&mut out, &line);
            inst.push(line);
        });
        let store = inst.finish();
        if let Err(e) = walked {
            return (Finished::failed(report(ev, &e)), None);
        }
        let store = match store {
            Ok(r) => r,
            Err(e) => return (Finished::failed(e.report()), None),
        };
        inst_stats = Some(store.stats);
        conn = Some(store.into_connection());
    }
    let finished = jobs_finish(&emitter, j, conn.as_mut(), inst_stats);
    (finished, out)
}

/// Evaluates and submits the jobs in one process (`--submit --max-memory-size 0`).
fn jobs_submit(
    ev: &mut Evaluator,
    a: EvalArgs,
    j: &JobsArgs,
    endpoint: SubmitEndpoint,
    capture_out: bool,
) -> (Finished, Option<Vec<u8>>) {
    let mut out = capture_out.then(Vec::new);
    let submitter = match Submitter::start(ev, endpoint, None, None) {
        Ok(s) => s,
        Err(e) => return (Finished::failed(e.report()), None),
    };
    let mut code = 0;
    let walked = jobs_root(ev, a, j).and_then(|root| {
        jobs::run(ev, root, &mut |line| {
            if matches!(&line, Line::Error(e) if e.fatal) {
                code = 1;
            }
            capture(&mut out, &line);
            submitter.push(line);
        })
    });
    if let Err(e) = walked {
        code = report(ev, &e);
        submitter.fatal(e.msg.to_string());
    }
    if j.submit_read_set {
        let rs = if code == 0 {
            ReadSet::capture(ev, capture_out)
        } else {
            ReadSet::Incomplete
        };
        submitter.read_set(rs);
    }
    let submitted = match submitter.finish() {
        Ok(s) => s,
        Err(e) => return (Finished::failed(e.report()), None),
    };
    if ev.session().settings().stats >= 1 {
        ev.print_stats();
    }
    let finished = Finished {
        code,
        stats: Some(jobs::Stats {
            jobs: submitted.targets,
            errors: submitted.errors,
        }),
        inst: None,
    };
    (finished, out)
}

/// Drives `--max-memory-size` workers for `--submit`, then sends the closing
/// stream carrying the shared `run_id` and final `RunStatus`.
fn jobs_submit_collector(
    argv: &[String],
    workers: usize,
    j: &JobsArgs,
    endpoint: &SubmitEndpoint,
    handoff: Option<Handoff>,
    t0: Instant,
) -> i32 {
    let run_id = match RunId::generate() {
        Ok(id) => id,
        Err(e) => return e.report(),
    };
    let mut worker_args = argv.to_vec();
    worker_args.push("--iets-submit-run-id".into());
    worker_args.push(run_id.to_hex());
    if let Some(h) = &handoff {
        worker_args.push("--iets-jobs-trace-dir".into());
        worker_args.push(argv::encode(h.dir().as_os_str().to_owned()));
    }

    let counts = Arc::new(Mutex::new((jobs::Stats::default(), false)));
    let c = Arc::clone(&counts);
    let out = handoff.as_ref().map(Handoff::output);
    let sink: Sink = Arc::new(Mutex::new(Box::new(move |line| {
        if let Some(out) = &out {
            out.lock().unwrap().push(&line);
        }
        let mut st = c.lock().unwrap();
        match line {
            Line::Job(_) => st.0.jobs += 1,
            Line::Error(e) => {
                st.0.errors += 1;
                if e.fatal {
                    st.1 = true;
                }
            }
        }
    })));
    let collected = run_collector(&worker_args, workers, sink);
    let (stats, had_fatal) = *counts.lock().unwrap();
    let (complete, fatal_msg, mut code) = match collected {
        Ok(()) if !had_fatal => (true, None, 0),
        Ok(()) => (false, None, 1),
        Err(e) => {
            let msg = e.to_string();
            (false, Some(msg), e.report())
        }
    };
    let spawned = Session::current().jobs.spawned.load(Ordering::Relaxed) as u64;
    if let Err(e) = submit_run_end(
        endpoint,
        run_id,
        complete,
        fatal_msg,
        j.submit_read_set,
        spawned,
    ) {
        let end_code = e.report();
        if code == 0 {
            code = end_code;
        }
    }
    jobs_summary(j, stats, None, t0);
    if code == 0
        && stats.errors == 0
        && let Some(h) = handoff
    {
        h.write(j.tables);
    }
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
/// `key` is the digest of its cache's key, which the collector checks
/// against its own.
fn jobs_worker(
    ev: &mut Evaluator,
    a: EvalArgs,
    j: &JobsArgs,
    transport: &Transport,
    key: Option<String>,
    submit: Option<(SubmitEndpoint, Option<RunId>)>,
) -> i32 {
    let before_diag = ev.session().log.diagnostic_lines();
    let out: Out = Arc::new(Mutex::new(Box::new(io::stdout())));
    let root = match jobs_root(ev, a, j) {
        Ok(r) => r,
        Err(e) => return worker_error(&out, jobs::error_report(ev, &e)),
    };
    if ignored::nix_config_was_seen() {
        write_out(&out, MSG_NIX_CONFIG.as_bytes());
    }
    let output = if let Some((endpoint, run_id)) = submit {
        let o = out.clone();
        match Submitter::start(
            ev,
            endpoint,
            run_id,
            Some(Box::new(move |line| write_settled(&o, &line))),
        ) {
            Ok(submitter) => WorkerOutput::Submit {
                submitter,
                read_set: match (j.submit_read_set, j.trace_dir.is_some()) {
                    (false, _) => ReadSetMode::Off,
                    (true, false) => ReadSetMode::Take,
                    (true, true) => ReadSetMode::Snapshot,
                },
            },
            Err(e) => return worker_error(&out, e.to_report()),
        }
    } else if j.opts.no_instantiate {
        WorkerOutput::Direct
    } else {
        match Store::open(
            transport,
            j.gc_roots_dir.clone(),
            ev.drv.drvs.clone(),
            ev.known.clone(),
        ) {
            Ok(store) => {
                let o = out.clone();
                WorkerOutput::Instantiate(Instantiator::start(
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
    match run_worker(ev, root, output, j.max_memory, &out) {
        Ok(()) => {
            if let Some(dir) = &j.trace_dir {
                let run = ev.recorder(j.tables).since(before_diag).finish();
                trace_handoff::write_worker_run(dir, run, key.as_deref());
            }
            0
        }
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
    handoff: Option<Handoff>,
    t0: Instant,
) -> i32 {
    let mut worker_args = argv.to_vec();
    if let Some(h) = &handoff {
        worker_args.push("--iets-jobs-trace-dir".into());
        worker_args.push(argv::encode(h.dir().as_os_str().to_owned()));
    }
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
        let out = handoff.as_ref().map(Handoff::output);
        Arc::new(Mutex::new(Box::new(move |line: Line| {
            if let Some(out) = &out {
                out.lock().unwrap().push(&line);
            }
            match &tx {
                Some(tx) => {
                    let _ = tx.send(line);
                }
                None => em.lock().unwrap().emit(line),
            }
        })))
    };
    let collected = run_collector(&worker_args, workers, sink);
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
    let finished = jobs_finish(&emitter, j, conn.as_mut(), None);
    let cacheable = finished.cacheable();
    let code = finished.summarize(j, t0);
    if cacheable && let Some(h) = handoff {
        h.write(j.tables);
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker reads a copy of the value the main process read, through a
    /// file: neither a later change to the file, nor a value longer than one
    /// argument may be, nor one shaped like a jobs flag reaches its argv.
    #[test]
    fn workers_get_the_arg_file_the_main_process_read() {
        let dir = tempfile::tempdir().unwrap();
        let (system, flag, big) = (
            dir.path().join("system.txt"),
            dir.path().join("flag.txt"),
            dir.path().join("big.txt"),
        );
        fs::write(&system, "aarch64-linux").unwrap();
        fs::write(&flag, "--quiet").unwrap();
        let large = "x".repeat(200 << 10);
        fs::write(&big, &large).unwrap();
        let argv: Vec<String> = [
            "--arg-from-file",
            "system",
            system.to_str().unwrap(),
            "--arg-from-file",
            "flag",
            flag.to_str().unwrap(),
            "--arg-from-file",
            "big",
            big.to_str().unwrap(),
            "--max-memory-size",
            "1024",
            "ci.nix",
        ]
        .map(String::from)
        .to_vec();
        let (mut j, mut a) = parse_jobs_args(&argv);
        read_sources(&mut j, &mut a);
        fs::write(&system, "x86_64-linux").unwrap();
        let (out, snapshots) = worker_argv(&argv, &j, true).unwrap();
        let snapshots = snapshots.expect("a snapshot directory");
        let tail = &out[out.len() - argv.len()..];
        for (k, (name, value)) in [
            ("system", "aarch64-linux"),
            ("flag", "--quiet"),
            ("big", &large),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(tail[3 * k..3 * k + 2], ["--arg-from-file", name]);
            assert!(tail[3 * k + 2].starts_with(snapshots.path().to_str().unwrap()));
            assert_eq!(fs::read_to_string(&tail[3 * k + 2]).unwrap(), value);
        }
        assert_eq!(tail[9..], ["--max-memory-size", "1024", "ci.nix"]);
        assert!(!out.iter().any(|a| a == "--quiet" || a.len() > 4096));
    }

    /// A worker evaluates with the purity this process keyed the cache on,
    /// whatever nix.conf says when it starts, and a run that reads no value
    /// makes no snapshot directory.
    #[test]
    fn workers_get_the_purity_the_main_process_resolved() {
        let argv: Vec<String> = ["--max-memory-size", "1024", "ci.nix"]
            .map(String::from)
            .to_vec();
        let (j, _) = parse_jobs_args(&argv);
        for (pure, flag) in [(true, "--pure-eval"), (false, "--impure")] {
            let (out, snapshots) = worker_argv(&argv, &j, pure).unwrap();
            assert!(snapshots.is_none());
            let tail = &out[out.len() - argv.len() - 1..];
            assert_eq!(tail[0], flag);
            assert_eq!(tail[1..], argv[..]);
        }
    }
}
