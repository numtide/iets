//! Proto-mode instantiation runner (`--format proto|proto-json` and `--submit URL`).
//!
//! Shared by `iets eval-jobs` and `iets plumbing resolve`, keeping ConnectRPC
//! transport, option fingerprinting, and streaming below the CLI porcelain
//! layer. On WASI, proto runners return a usage error while `OutputFormat`
//! stays available for uniform flag parsing.

#[cfg(not(target_os = "wasi"))]
use std::io::{self, BufWriter, Write};
#[cfg(not(target_os = "wasi"))]
use std::ops::ControlFlow;

#[cfg(not(target_os = "wasi"))]
use crate::api::report_of;
use crate::api::{EvalArgs, Input, abs_path, cwd, flake_ref, lookup_name, options_key};
use crate::config;
use crate::error::{Error, Result};
use crate::eval::{EvalConfig, Evaluator};
use crate::jobs::Opts;
use crate::jobs::collector::Out;
#[cfg(not(target_os = "wasi"))]
use crate::jobs::collector::{MSG_SUBMIT_PART, WorkerSink, run_worker_with, write_out};
#[cfg(not(target_os = "wasi"))]
use crate::jobs::line::{ErrorLine, Job};
#[cfg(not(target_os = "wasi"))]
use crate::jobs::{self, Line};
use crate::project;
#[cfg(not(target_os = "wasi"))]
use crate::proto::client::{EvalSubmitter, check_submit_endpoint, submit_run_end};
#[cfg(not(target_os = "wasi"))]
use crate::proto::lower::LowerState;
#[cfg(not(target_os = "wasi"))]
use crate::proto::pb::iets::eval::v1::EvalEvent;
#[cfg(not(target_os = "wasi"))]
use crate::proto::stream::{EvalEmitter, EvalError, EvalTarget, ProtoFrameWriter};
use crate::runtime::Word;
use crate::source::SourceRef;
use crate::store::hash;
use crate::store::path::{StorePath, store_dir};
use crate::sys::{self, OsStrExt};
use crate::trace::key::{Key, has_relative_path};

pub use crate::proto::{OutputFormat, StreamMeta};

/// Target destination for one proto-mode instantiation run.
pub enum ProtoSinkTarget<'a> {
    Stdout(OutputFormat),
    Submit(&'a str),
}

/// One resolved derivation target from `iets plumbing resolve`.
pub struct ResolvedTarget {
    pub attr_path: Vec<String>,
    pub drv_path: StorePath,
    pub outputs: Vec<String>,
}

/// Summary counters returned by proto runners for CLI status output.
pub struct ProtoSummary {
    pub kind: &'static str,
    pub targets: u64,
    pub build_nodes: u64,
    pub pruned_nodes: u64,
    pub source_nodes: u64,
    pub errors: u64,
    pub saw_fatal: bool,
    pub broken_pipe: bool,
}

/// The tracing cache's key, which holds every argument. `None` for a session
/// that has not read nix.conf yet, as a library may defer it: what it will
/// trust (`builtins.fetchClosure`) is not known, so there is no key a cache
/// could reuse, and it stays unread. Without an input, or with a flake
/// reference that does not parse, the run fails before it streams a target.
fn base_options_key(eval_args: &EvalArgs, command: &str, cfg: &EvalConfig) -> Option<Key> {
    let conf = cfg.configured_session().nix_conf.get()?;
    let mut k = options_key(eval_args, command, cfg, &[], conf).unwrap_or_else(|| {
        let mut fallback = Key::new(command);
        fallback.flag("pure-eval", cfg.is_pure());
        fallback.field("system", cfg.current_system().as_bytes());
        fallback.field("store-dir", store_dir().as_bytes());
        fallback
    });
    // the cache key folds the import-from-derivation policy into one flag
    // (does it differ from the default); which outputs an evaluation may
    // read depends on both settings
    let (allow, trace) = config::import_from_derivation(cfg.configured_session());
    k.flag("ifd-allow", allow);
    k.flag("ifd-trace", trace);
    // with tracing on, a command that builds reads a cached output that one
    // which builds nothing (`--readonly-mode`, every proto eval-jobs) refuses
    k.flag("builds", cfg.configured_builds());
    Some(k)
}

/// Computes a 32-byte SHA-256 fingerprint of effective evaluation settings by
/// extending `crate::api::cache_key` with `eval-jobs` options and `--select`.
/// An `--arg-from-file` or `--arg-from-stdin` value is in `eval_args` as the
/// string it binds, so it hashes as the equal `--argstr`. Empty for a session
/// that has not read nix.conf (`StreamHeader.eval_options_fingerprint`).
pub fn eval_options_fingerprint(
    eval_args: &EvalArgs,
    cfg: &EvalConfig,
    opts: Opts,
    select: Option<&str>,
) -> Vec<u8> {
    let Some(mut k) = base_options_key(eval_args, "eval-jobs-proto", cfg) else {
        return Vec::new();
    };
    // a flake reference without a fragment names the whole flake or its
    // default output, as `flake_whole` says (`api::evaluate`)
    let whole = match &eval_args.input {
        Some(Input::Flake(f)) => {
            eval_args.flake_whole && flake_ref(f, &cwd()).is_ok_and(|fr| fr.attr.is_empty())
        }
        _ => false,
    };
    k.flag("flake-whole", whole);
    if let Some(sel) = select {
        k.field("select", sel.as_bytes());
        // a relative path in it names a file under the working directory
        if has_relative_path(sel) {
            k.field("select-cwd", &cwd());
        }
    }
    k.flag("force-recurse", opts.force_recurse);
    k.flag("meta", opts.meta);
    k.flag("provenance", opts.provenance);
    k.field("chunks", &opts.chunks.to_le_bytes());
    k.field("chunk", &opts.chunk.to_le_bytes());
    k.field("chunk-depth", &opts.chunk_depth.to_le_bytes());
    k.finish_bytes().to_vec()
}

/// Computes a 32-byte SHA-256 fingerprint of effective `plumbing resolve`
/// evaluation settings; empty for a session that has not read nix.conf.
pub fn resolve_options_fingerprint(
    eval_args: &EvalArgs,
    cfg: &EvalConfig,
    prefixes: &str,
    want: &str,
    walk: &str,
) -> Vec<u8> {
    let Some(mut k) = base_options_key(eval_args, "plumbing-resolve-proto", cfg) else {
        return Vec::new();
    };
    k.field("prefixes", prefixes.as_bytes());
    k.field("want", want.as_bytes());
    k.field("walk", walk.as_bytes());
    k.finish_bytes().to_vec()
}

/// Resolves `StreamHeader.source_root` as raw OS path bytes matching
/// `LocalPath.path` when evaluating from a single local checkout root (a local
/// flake working tree, or the project root of a file: its directory when no
/// marker is above it, as for [`crate::api::project_root`], the root a pure
/// evaluation reads below). Returns empty bytes for expressions, lookup
/// paths, and commit/locked flakes.
pub fn eval_source_root(eval_args: &EvalArgs) -> Vec<u8> {
    let cwd = cwd();
    let root = match eval_args.input.as_ref() {
        Some(Input::File(f)) if lookup_name(f).is_none() => {
            let p = sys::path_from_internal(&abs_path(f, &cwd));
            let dir = if p.is_dir() {
                p
            } else {
                p.parent().map_or(p.clone(), |parent| parent.to_path_buf())
            };
            project::find(&dir).unwrap_or(dir)
        }
        Some(Input::Flake(f)) => match flake_ref(f, &cwd) {
            Ok(fr) => match fr.source {
                SourceRef::Path(p)
                | SourceRef::Tracked { root: p, .. }
                | SourceRef::Submodules { root: p, .. } => p,
                SourceRef::Commit { .. } | SourceRef::Locked(_) => return Vec::new(),
            },
            Err(_) => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    // spelled as `LocalPath.path` is, its links resolved: a checkout reached
    // through a link would otherwise prefix none of its sources
    let root = sys::fs::canonicalize(&root).unwrap_or(root);
    root.as_os_str().as_bytes().to_vec()
}

#[cfg(not(target_os = "wasi"))]
struct StdoutSink<'a> {
    out: BufWriter<io::StdoutLock<'a>>,
    format: OutputFormat,
    proto_writer: ProtoFrameWriter,
    emitter: EvalEmitter,
    state: LowerState,
    broken_pipe: bool,
}

#[cfg(not(target_os = "wasi"))]
enum ProtoSink<'a> {
    Stdout(Box<StdoutSink<'a>>),
    Submit(EvalSubmitter),
}

#[cfg(not(target_os = "wasi"))]
impl<'a> ProtoSink<'a> {
    fn start(
        stdout: &'a io::Stdout,
        state: LowerState,
        sink_target: ProtoSinkTarget<'_>,
        meta: StreamMeta,
        include_locations: bool,
    ) -> Result<Self> {
        match sink_target {
            ProtoSinkTarget::Stdout(OutputFormat::Json) => Err(Error::Usage(
                "a proto stream on stdout is --format proto or proto-json, not json".into(),
            )),
            ProtoSinkTarget::Stdout(format) => {
                let mut out = BufWriter::with_capacity(256 * 1024, stdout.lock());
                let mut proto_writer = ProtoFrameWriter::new();
                let mut emitter = EvalEmitter::with_capacity(state.drv_count());
                let mut broken_pipe = false;
                emitter.emit_header(state.store_dir(), meta, |f| {
                    Self::write_stdout_frame(
                        &mut out,
                        format,
                        &mut proto_writer,
                        &mut broken_pipe,
                        &f,
                    )
                })?;
                Ok(Self::Stdout(Box::new(StdoutSink {
                    out,
                    format,
                    proto_writer,
                    emitter,
                    state,
                    broken_pipe,
                })))
            }
            ProtoSinkTarget::Submit(endpoint) => {
                let submitter = EvalSubmitter::start(endpoint, state, meta, include_locations)?;
                Ok(Self::Submit(submitter))
            }
        }
    }

    fn write_stdout_frame(
        out: &mut BufWriter<io::StdoutLock<'_>>,
        format: OutputFormat,
        proto_writer: &mut ProtoFrameWriter,
        broken_pipe: &mut bool,
        frame: &EvalEvent,
    ) -> Result<()> {
        if *broken_pipe {
            return Ok(());
        }
        let res = match format {
            OutputFormat::Proto => proto_writer.write_frame(out, frame),
            OutputFormat::ProtoJson => proto_writer.write_json_frame(out, frame),
            OutputFormat::Json => unreachable!("ProtoSink::start refuses json on stdout"),
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                *broken_pipe = true;
                Ok(())
            }
            Err(e) => Err(Error::io("writing eval frame to stdout", e)),
        }
    }

    fn emit_target(&mut self, target: EvalTarget, include_locations: bool) -> Result<()> {
        match self {
            Self::Stdout(s) => {
                let attr_path = target.attr_path.clone();
                let mut stepper = s.emitter.start_target(target);
                loop {
                    match stepper.next_frame(&mut s.emitter, &s.state, include_locations, None) {
                        Ok(Some(frame)) => {
                            Self::write_stdout_frame(
                                &mut s.out,
                                s.format,
                                &mut s.proto_writer,
                                &mut s.broken_pipe,
                                &frame,
                            )?;
                            if s.broken_pipe {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            // Lowering error on one derivation emits a scoped
                            // non-fatal TargetError rather than aborting siblings.
                            let err_frame = s.emitter.make_error(EvalError {
                                attr_path,
                                message: e.to_string(),
                                fatal: false,
                            });
                            Self::write_stdout_frame(
                                &mut s.out,
                                s.format,
                                &mut s.proto_writer,
                                &mut s.broken_pipe,
                                &err_frame,
                            )?;
                            break;
                        }
                    }
                }
                Ok(())
            }
            Self::Submit(submitter) => submitter.send_target(target),
        }
    }

    fn emit_line(&mut self, line: Line, include_locations: bool) -> Result<()> {
        match line {
            Line::Job(mut job) => {
                let meta_json = job
                    .extra
                    .remove("meta")
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                self.emit_target(
                    EvalTarget {
                        attr_path: job.attr_path,
                        drv_path: job.drv_path,
                        meta_json,
                        outputs: Vec::new(),
                    },
                    include_locations,
                )
            }
            Line::Error(err) => self.emit_error(EvalError {
                attr_path: err.attr_path,
                message: err.error,
                fatal: err.fatal,
            }),
        }
    }

    fn emit_error(&mut self, err: EvalError) -> Result<()> {
        match self {
            Self::Stdout(s) => s.emitter.emit_error(err, |f| {
                Self::write_stdout_frame(
                    &mut s.out,
                    s.format,
                    &mut s.proto_writer,
                    &mut s.broken_pipe,
                    &f,
                )
            }),
            Self::Submit(submitter) => submitter.send_error(err),
        }
    }

    fn is_broken_pipe(&self) -> bool {
        matches!(self, Self::Stdout(s) if s.broken_pipe)
    }

    fn finish(self) -> Result<ProtoSummary> {
        match self {
            Self::Stdout(mut s) => {
                let summary = s.emitter.emit_summary(|f| {
                    Self::write_stdout_frame(
                        &mut s.out,
                        s.format,
                        &mut s.proto_writer,
                        &mut s.broken_pipe,
                        &f,
                    )
                })?;
                if !s.broken_pipe
                    && let Err(e) = s.out.flush()
                {
                    if e.kind() == io::ErrorKind::BrokenPipe {
                        s.broken_pipe = true;
                    } else {
                        return Err(Error::io("flushing proto stream to stdout", e));
                    }
                }
                Ok(ProtoSummary {
                    kind: "proto",
                    targets: summary.target_count,
                    build_nodes: summary.build_node_count,
                    pruned_nodes: summary.pruned_node_count,
                    source_nodes: summary.source_node_count,
                    errors: summary.error_count,
                    saw_fatal: s.emitter.saw_fatal(),
                    broken_pipe: s.broken_pipe,
                })
            }
            Self::Submit(submitter) => {
                let (receipt, summary) = submitter.finish()?;
                Ok(ProtoSummary {
                    kind: "submit",
                    targets: receipt.accepted_targets,
                    build_nodes: receipt.accepted_build_nodes,
                    pruned_nodes: receipt.pruned_nodes,
                    source_nodes: receipt.accepted_source_nodes,
                    errors: summary.error_count,
                    saw_fatal: !summary.tree_complete,
                    broken_pipe: false,
                })
            }
        }
    }
}

/// Walks `root` via `jobs::run_until` and streams typed `iets.eval.v1` frames
/// either to stdout (`--format proto|proto-json`) or to a remote ConnectRPC
/// `EvalSubmissionService` server (`--submit URL`), blocking its thread
/// (`EvalSubmitter`). With `keep_drv_source` and no `keep_aterm`, as on the
/// command line, it streams a derivation once: only evaluation renders one
/// it sent again.
#[cfg(not(target_os = "wasi"))]
pub fn run_jobs_proto(
    ev: &mut Evaluator,
    root: Word,
    sink_target: ProtoSinkTarget<'_>,
    meta: StreamMeta,
    include_locations: bool,
) -> Result<ProtoSummary> {
    let state = LowerState::from_evaluator(ev);
    let stdout = io::stdout();
    let mut sink = ProtoSink::start(&stdout, state, sink_target, meta, include_locations)?;

    let mut stream_err: Option<Error> = None;
    let walk = jobs::run_until(ev, root, &mut |line| {
        if let Err(e) = sink.emit_line(line, include_locations) {
            stream_err = Some(e);
            return ControlFlow::Break(());
        }
        if sink.is_broken_pipe() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    if let Some(e) = stream_err {
        return Err(e);
    }
    if sink.is_broken_pipe() {
        return sink.finish();
    }
    if let Err(e) = walk {
        let rep = report_of(ev, &e);
        rep.emit();
        sink.emit_error(EvalError {
            attr_path: Vec::new(),
            message: rep.text(),
            fatal: true,
        })?;
    }
    sink.finish()
}

/// Streams a pre-resolved list of derivation targets (from `plumbing resolve`)
/// as typed `iets.eval.v1` frames to stdout or a ConnectRPC `EvalSubmissionService`.
/// It blocks its thread, as [`run_jobs_proto`] does.
#[cfg(not(target_os = "wasi"))]
pub fn run_resolved_proto(
    ev: &mut Evaluator,
    targets: Vec<ResolvedTarget>,
    sink_target: ProtoSinkTarget<'_>,
    meta: StreamMeta,
    include_locations: bool,
) -> Result<ProtoSummary> {
    let state = LowerState::from_evaluator(ev);
    let stdout = io::stdout();
    let mut sink = ProtoSink::start(&stdout, state, sink_target, meta, include_locations)?;

    for target in targets {
        sink.emit_target(
            EvalTarget {
                attr_path: target.attr_path,
                drv_path: target.drv_path,
                meta_json: None,
                outputs: target.outputs,
            },
            include_locations,
        )?;
        if sink.is_broken_pipe() {
            break;
        }
    }
    sink.finish()
}

/// Validates a `--submit` endpoint URI, query parameters, auth sources, and
/// TLS configuration without opening a network connection. A `token-file`
/// must be there, and is read once by each stream: a run of several streams
/// (`reopened`, collector workers) needs a regular file, not a FIFO.
#[cfg(not(target_os = "wasi"))]
pub fn validate_submit_endpoint(endpoint: &str, reopened: bool) -> Result<()> {
    check_submit_endpoint(endpoint, reopened)?.check_tls()
}

/// WASI stub for [`validate_submit_endpoint`].
#[cfg(target_os = "wasi")]
pub fn validate_submit_endpoint(_endpoint: &str, _reopened: bool) -> Result<()> {
    Err(Error::Usage(
        "proto output (--format proto or proto-json, and --submit) is not supported on this platform"
            .into(),
    ))
}

/// Collector worker loop for `--submit URL --max-memory-size N`: streams every
/// evaluated job and error for this worker's assigned paths over one
/// `Submit` RPC and closes the stream cleanly before restarting or exiting.
/// With `run_id` the stream is one part of that run (`EvalSummary.part`);
/// the collector ends the run ([`end_jobs_proto_run`]).
#[cfg(not(target_os = "wasi"))]
#[allow(clippy::too_many_arguments)]
pub fn run_jobs_proto_worker(
    ev: &mut Evaluator,
    root: Word,
    endpoint: &str,
    meta: StreamMeta,
    run_id: Option<Vec<u8>>,
    include_locations: bool,
    max_memory_mb: u64,
    out: &Out,
) -> Result<()> {
    struct SubmitWorkerSink<'o> {
        submitter: EvalSubmitter,
        out: &'o Out,
        /// The errors the collector hears of another way: error lines, and
        /// the walk's own failure.
        reported: u64,
    }

    impl WorkerSink for SubmitWorkerSink<'_> {
        fn on_job(&mut self, mut job: Job) -> Result<()> {
            let meta_json = job
                .extra
                .remove("meta")
                .and_then(|bytes| String::from_utf8(bytes).ok());
            self.submitter.send_target(EvalTarget {
                attr_path: job.attr_path,
                drv_path: job.drv_path,
                meta_json,
                outputs: Vec::new(),
            })
        }

        fn on_error(&mut self, err: &ErrorLine) -> Result<()> {
            self.reported += 1;
            self.submitter.send_error(EvalError {
                attr_path: err.attr_path.clone(),
                message: err.error.clone(),
                fatal: err.fatal,
            })
        }

        /// A fatal frame, so the summary says the tree is not complete. The
        /// stream may be what failed; the walk's own error is reported
        /// either way.
        fn on_abort(&mut self, err: &Error) {
            self.reported += 1;
            let _ = self.submitter.send_error(EvalError {
                attr_path: Vec::new(),
                message: err.to_string(),
                fatal: true,
            });
        }

        /// A fatal error reached the collector as its line, and an abort
        /// as the walk's error: what is left is that the stream closed, and
        /// the targets it could not send, which only the stream knew of.
        fn finish(self) -> Result<()> {
            let (_, summary) = self.submitter.finish()?;
            let unreported = summary.error_count.saturating_sub(self.reported);
            write_out(
                self.out,
                format!("{MSG_SUBMIT_PART}{unreported}").as_bytes(),
            );
            Ok(())
        }
    }

    let state = LowerState::from_evaluator(ev);
    let submitter = match run_id {
        Some(id) => EvalSubmitter::start_part(endpoint, state, meta, include_locations, id),
        None => EvalSubmitter::start(endpoint, state, meta, include_locations),
    }?;
    let sink = SubmitWorkerSink {
        submitter,
        out,
        reported: 0,
    };
    run_worker_with(ev, root, max_memory_mb, out, sink)
}

/// A new id for a multi-process run (`StreamHeader.run_id`). A receiver
/// groups the parts by it, so a fill that fails is an error, never a
/// zeroed id another run could share.
pub fn new_run_id() -> Result<Vec<u8>> {
    let mut id = vec![0u8; 16];
    getrandom::fill(&mut id).map_err(|e| Error::Protocol(format!("generating a run id: {e}")))?;
    Ok(id)
}

/// `id` as the argument a worker is passed.
pub fn run_id_arg(id: &[u8]) -> String {
    let mut hex = String::new();
    hash::base16_encode_into(&mut hex, id);
    hex
}

/// The run id a worker was passed.
pub fn parse_run_id(arg: &str) -> Result<Vec<u8>> {
    hash::base16_decode(arg).map_err(|e| Error::Usage(format!("bad run id '{arg}': {e}")))
}

/// Ends the multi-process run `run_id` once every worker's stream closed:
/// one more stream with no nodes, whose `EvalSummary.tree_complete` is
/// `complete` and whose `EvalSummary.close` gives `expected_part_count`, so a
/// receiver knows the parts it received are the whole run.
#[cfg(not(target_os = "wasi"))]
pub fn end_jobs_proto_run(
    endpoint: &str,
    meta: StreamMeta,
    run_id: Vec<u8>,
    expected_part_count: u32,
    complete: bool,
) -> Result<()> {
    submit_run_end(endpoint, meta, run_id, expected_part_count, complete)
}

/// WASI stub for [`end_jobs_proto_run`].
#[cfg(target_os = "wasi")]
pub fn end_jobs_proto_run(
    _endpoint: &str,
    _meta: StreamMeta,
    _run_id: Vec<u8>,
    _expected_part_count: u32,
    _complete: bool,
) -> Result<()> {
    Err(Error::Usage(
        "proto output (--format proto or proto-json, and --submit) is not supported on this platform"
            .into(),
    ))
}

/// WASI stub for [`run_jobs_proto_worker`].
#[cfg(target_os = "wasi")]
#[allow(clippy::too_many_arguments)]
pub fn run_jobs_proto_worker(
    _ev: &mut Evaluator,
    _root: Word,
    _endpoint: &str,
    _meta: StreamMeta,
    _run_id: Option<Vec<u8>>,
    _include_locations: bool,
    _max_memory_mb: u64,
    _out: &Out,
) -> Result<()> {
    Err(Error::Usage(
        "proto output (--format proto or proto-json, and --submit) is not supported on this platform"
            .into(),
    ))
}

/// WASI stub returning a usage error when proto mode is requested on WASI.
#[cfg(target_os = "wasi")]
pub fn run_jobs_proto(
    _ev: &mut Evaluator,
    _root: Word,
    _sink_target: ProtoSinkTarget<'_>,
    _meta: StreamMeta,
    _include_locations: bool,
) -> Result<ProtoSummary> {
    Err(Error::Usage(
        "proto output (--format proto or proto-json, and --submit) is not supported on this platform"
            .into(),
    ))
}

/// WASI stub returning a usage error when proto mode is requested on WASI.
#[cfg(target_os = "wasi")]
pub fn run_resolved_proto(
    _ev: &mut Evaluator,
    _targets: Vec<ResolvedTarget>,
    _sink_target: ProtoSinkTarget<'_>,
    _meta: StreamMeta,
    _include_locations: bool,
) -> Result<ProtoSummary> {
    Err(Error::Usage(
        "proto output (--format proto or proto-json, and --submit) is not supported on this platform"
            .into(),
    ))
}
