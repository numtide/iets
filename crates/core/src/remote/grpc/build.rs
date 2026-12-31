//! The `grpc://` protocol calls, the counterpart of the worker backend
//! (`build::backend::Worker`): one `QueryValidPaths`, one
//! `AddMultipleToStore` of what the store lacks, the builds, and `FetchNars`
//! for the outputs. Each build is a `Want` on the `Schedule` stream, then
//! `BuildDerivation` on the worker that the scheduler assigned. `backend.rs`
//! drives these calls as the dispatcher's backend.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Seek, Write};

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use std::{mem, result, thread};
use zstd::stream::raw::{InBuffer, Operation, OutBuffer};

use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::build::backend::{self, Drv};
use crate::error::{Error, Result};
use crate::log::{Activity, RES_BUILD_LOG_LINE, RES_SET_PHASE};
use crate::remote::plan;
use crate::session;
use crate::store::drv::Derivation;
use crate::store::nar::restore_path;
use crate::store::path::StorePath;
use crate::store::source::SourceKind;

use super::super::copy::topo_sort;
use super::super::event::{Event, Log, Phase};
use super::super::plan::{Object, Plan};
use super::super::worker::Connection;
use super::super::worker::wire::{write_object, write_u64};
use super::drvwire::{BUILD_PROTOCOL, BuildResult, PathInfo, write_basic_derivation};
use super::sched::{Answer, Sched};
use super::{Client, Headers, c_request, first_line, gone_away, proto};

/// The shared timings, and what only this transport counts.
#[derive(Debug, Default, Clone)]
pub struct Timings {
    pub common: backend::Timings,
    pub drvs: usize,
    pub drvs_cached: usize,
    pub calls: usize,
}

impl Timings {
    pub fn report(&self, plan: &Plan, plan_time: Duration) -> String {
        let built = format!("{} drvs, {} already valid, ", self.drvs, self.drvs_cached);
        format!(
            "{}\ngrpc: {} calls",
            self.common.report(plan, plan_time, "gRPC", "store", &built),
            self.calls
        )
    }
}

/// The sources the client cannot produce (an input-addressed build output
/// pinned with `builtins.storePath`): the store fetches them instead. A worker
/// substitutes an input when the build asks for it (daemon/main.cc:
/// `gatherInputs`), so here we only check that some substituter has them,
/// which is what `QueryValidPaths` with `substitute` answers.
pub fn substitute(c: &mut Client, paths: &[StorePath], t: &mut Timings) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = paths.iter().map(|p| p.base_name().to_string()).collect();
    let known = query(c, &names, true, t)?;
    for p in paths {
        if !known.contains(p.base_name()) {
            return Err(Error::Store(format!(
                "'{p}' is not in the local store and no substituter of '{}' has it",
                c.cfg.authority
            )));
        }
    }
    Ok(())
}

/// Derivations parsed from their ATerms: every derivation of the batch's
/// closure, since the client walks it.
pub fn drv_table(drvs: &[Drv]) -> Result<BTreeMap<StorePath, Derivation>> {
    let mut out = BTreeMap::new();
    for d in drvs {
        let drv = Derivation::parse(&d.aterm, Derivation::name_from_path(&d.path)?)?;
        out.insert(d.path.clone(), drv);
    }
    Ok(out)
}

/// The store path of `drv_path!output`, statically.
pub fn output_path(
    drvs: &BTreeMap<StorePath, Derivation>,
    drv_path: &StorePath,
    output: &str,
) -> Option<StorePath> {
    let drv = drvs.get(drv_path)?;
    drv.outputs
        .get(output)?
        .path(&drv.name, output)
        .ok()
        .flatten()
}

/// `QueryValidPaths` on store path base names, in one call.
pub fn query_valid_paths(
    c: &mut Client,
    names: &[String],
    t: &mut Timings,
) -> Result<HashSet<String>> {
    if names.is_empty() {
        return Ok(HashSet::new());
    }
    query(c, names, false, t)
}

/// QueryMissing takes full, opaque store paths and replies with base names.
/// Only its negative answers are useful here. A cache entry can still fail
/// to download, so only QueryValidPaths can spare a build.
pub fn query_outputs(
    c: &mut Client,
    paths: &[StorePath],
    mode: plan::PathQuery,
    t: &mut Timings,
) -> Result<HashSet<String>> {
    if mode == plan::PathQuery::Unknown {
        t.calls += 1;
        let req = proto::QueryMissingRequest {
            targets: paths.iter().map(ToString::to_string).collect(),
        };
        let reply = c.call("QueryMissing", |mut stub, h| {
            let req = req.clone();
            async move { stub.query_missing(c_request(req, &h)).await }
        });
        // This is speculative. If the endpoint lacks QueryMissing or a
        // lookup fails, try substitution as each output is reached.
        return Ok(reply
            .map(|r| r.unknown.into_iter().collect())
            .unwrap_or_default());
    }
    let names: Vec<_> = paths.iter().map(|p| p.base_name().to_string()).collect();
    query(c, &names, mode == plan::PathQuery::Substitute, t)
}

fn query(
    c: &mut Client,
    names: &[String],
    substitute: bool,
    t: &mut Timings,
) -> Result<HashSet<String>> {
    t.calls += 1;
    query_valid(c, names, substitute)
}

/// Whether the store holds every one of `paths`. `substitute`: it may first
/// fetch the ones it lacks.
pub fn holds(c: &Client, paths: &[StorePath], substitute: bool) -> Result<bool> {
    let names: Vec<_> = paths.iter().map(|p| p.base_name().to_string()).collect();
    let valid = query_valid(c, &names, substitute)?;
    Ok(names.iter().all(|name| valid.contains(name)))
}

fn query_valid(c: &Client, names: &[String], substitute: bool) -> Result<HashSet<String>> {
    let req = proto::QueryValidPathsRequest {
        paths: names.to_vec(),
        substitute,
    };
    let reply = c.call("QueryValidPaths", |mut stub, h| {
        let req = req.clone();
        async move { stub.query_valid_paths(c_request(req, &h)).await }
    })?;
    Ok(reply.paths.into_iter().collect())
}

/// `QueryPathInfos`: the 1.16 `UnkeyedValidPathInfo` of each path the store
/// has, signatures included. The worker substitutes a path it
/// lacks from the cache first, so this also answers for cached outputs.
pub fn query_path_infos(
    c: &mut Client,
    paths: &[StorePath],
    t: &mut Timings,
) -> Result<HashMap<StorePath, PathInfo>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    t.calls += 1;
    let req = proto::QueryPathInfosRequest {
        paths: paths.iter().map(|p| p.base_name().to_string()).collect(),
    };
    let reply = c.call("QueryPathInfos", |mut stub, h| {
        let req = req.clone();
        async move { stub.query_path_infos(c_request(req, &h)).await }
    })?;
    let mut out = HashMap::new();
    for entry in reply.infos {
        let info = PathInfo::decode(&entry.path, &entry.info)?;
        out.insert(info.path.clone(), info);
    }
    Ok(out)
}

/// Ships `AddMultipleChunk`s to the channel, one message per `CHUNK` of
/// compressed bytes (pump.hh:`ZstdWriterSink`).
struct ChunkShip {
    tx: tokio::sync::mpsc::Sender<proto::AddMultipleChunk>,
    buf: Vec<u8>,
    sent: Arc<AtomicU64>,
}

/// pump.hh:`kChunkSize`.
const CHUNK: usize = 256 << 10;

impl ChunkShip {
    fn new(
        tx: tokio::sync::mpsc::Sender<proto::AddMultipleChunk>,
        sent: Arc<AtomicU64>,
    ) -> io::Result<Self> {
        // store.cc reads the flags from this first, uncompressed message.
        tx.blocking_send(proto::AddMultipleChunk {
            repair: false,
            check_sigs: true,
            data: Vec::new(),
        })
        .map_err(|_| closed())?;
        Ok(Self {
            tx,
            buf: Vec::with_capacity(CHUNK + (1 << 16)),
            sent,
        })
    }

    fn ship(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let data = mem::take(&mut self.buf);
        self.sent.fetch_add(data.len() as u64, Ordering::Relaxed);
        self.tx
            .blocking_send(proto::AddMultipleChunk {
                repair: false,
                check_sigs: true,
                data,
            })
            .map_err(|_| closed())
    }
}

impl Write for ChunkShip {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.ship()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.ship()
    }
}

/// `AddMultipleToStore`: one zstd stream of the worker-protocol framing (a
/// count, then each `ValidPathInfo` at 1.16 followed by its NAR), from the same
/// `write_object` the worker transport uses. Like the C++ sink, the stream is
/// flushed once, at the end; the reader decodes a partial frame fine.
/// `check_sigs`: a `fetchClosure` path may be input-addressed, so only its
/// narinfo's signatures vouch for it; CA sources and drvs need none.
pub fn add_multiple(c: &mut Client, objects: &[&Object], t: &mut Timings) -> Result<u64> {
    let deadline = Instant::now() + Duration::from_secs(c.cfg.connect_timeout);
    let mut pause = Duration::from_millis(500);
    loop {
        t.calls += 1;
        let headers = c.headers()?;
        match upload(c, objects, &headers) {
            Ok(n) => return Ok(n),
            Err(s) => {
                if !gone_away(&s) || Instant::now() + pause > deadline {
                    return Err(c.status_error(&s, "AddMultipleToStore"));
                }
                errln!("{}: {}, retrying", c.cfg.authority, first_line(s.message()));
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_secs(4));
            }
        }
    }
}

/// One `AddMultipleToStore` attempt. The NAR dump is synchronous and borrows
/// the plan, so it runs on a scoped thread while this one drives the stream.
fn upload(
    c: &Client,
    objects: &[&Object],
    headers: &Headers,
) -> result::Result<u64, tonic::Status> {
    let (tx, rx) = tokio::sync::mpsc::channel::<proto::AddMultipleChunk>(4);
    let mut stub = c.stub.clone();
    let rt = &c.rt;
    let n = objects.len();
    plan::prehash_drvs(objects);
    let sent = Arc::new(AtomicU64::new(0));
    thread::scope(|s| {
        let producer = {
            let tx = tx.clone();
            let sent = Arc::clone(&sent);
            s.spawn(session::bind(move || -> io::Result<()> {
                let ship = ChunkShip::new(tx, sent)?;
                let mut enc = zstd::stream::write::Encoder::new(ship, 1)?;
                write_u64(&mut enc, n as u64)?;
                for o in objects {
                    write_object(&mut enc, o)?;
                }
                enc.finish()?.flush()
            }))
        };
        drop(tx);
        let reply = rt.block_on(async {
            stub.add_multiple_to_store(c_request(ReceiverStream::new(rx), headers))
                .await
        });
        let written = producer.join().map_err(|_| {
            tonic::Status::internal("the AddMultipleToStore producer thread panicked")
        })?;
        upload_outcome(reply, written).map(|()| sent.load(Ordering::Relaxed))
    })
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "gRPC stream closed by peer")
}

/// The server status explains a stream the server broke better than the local
/// write error does (transfer.cc:addMultipleToStoreOnce). A stream this side
/// broke, a source that no longer dumps as evaluated, reaches the server only
/// as its end ("gRPC stream ended"), so the local error wins then.
fn upload_outcome<T>(
    reply: result::Result<T, tonic::Status>,
    written: io::Result<()>,
) -> result::Result<(), tonic::Status> {
    match (reply, written) {
        (_, Err(e)) if e.kind() != io::ErrorKind::BrokenPipe => {
            Err(tonic::Status::internal(e.to_string()))
        }
        (Err(status), _) => Err(status),
        (Ok(_), w) => w.map_err(|e| tonic::Status::internal(e.to_string())),
    }
}

/// The user's `timeout` and `max-silent-time`, in seconds. 0 is no limit.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
    pub build_timeout: u64,
    pub max_silent_time: u64,
}

/// One derivation the farm must build, in the shape `BuildDerivation` wants.
pub struct Job {
    /// What the farm builds.
    pub drv_path: StorePath,
    pub drv: Derivation,
    pub input_srcs: BTreeSet<StorePath>,
    pub features: Vec<String>,
    /// The derivation the batch asked for: `drv_path`, or the one that was
    /// resolved to it. The events and the messages of the build name it.
    pub shown: StorePath,
    /// The `.drv` of a resolved derivation. It was made after the upload, so
    /// the farm gets it on the worker's `NOT_FOUND`.
    resolved: Option<Object>,
    limits: Limits,
}

impl Job {
    /// The features the scheduler and the balancer route on are the ones Nix
    /// requires of a machine: a builder checks a derivation against them.
    pub fn new(
        drv_path: StorePath,
        drv: Derivation,
        input_srcs: BTreeSet<StorePath>,
        limits: Limits,
    ) -> Job {
        let features = drv.required_system_features().into_iter().collect();
        Job {
            shown: drv_path.clone(),
            drv_path,
            drv,
            input_srcs,
            features,
            resolved: None,
            limits,
        }
    }

    /// `drv` is `shown` resolved (`store::resolve`): its inputs are sources,
    /// and its path is that of the `.drv` Nix would write for it.
    pub fn resolved(shown: StorePath, drv: Derivation, limits: Limits) -> Result<Job> {
        let aterm = drv.unparse()?;
        let drv_path = drv.drv_path_for(&aterm)?;
        let object = Object::drv(drv_path.clone(), Arc::new(aterm), drv.input_srcs.clone());
        let mut job = Job::new(drv_path, drv, BTreeSet::new(), limits);
        job.input_srcs = job.drv.input_srcs.clone();
        job.shown = shown;
        job.resolved = Some(object);
        Ok(job)
    }

    fn request(&self, assign_id: u64) -> Result<proto::BuildDerivationRequest> {
        let mut drv = Vec::new();
        write_basic_derivation(&mut drv, &self.drv, &self.input_srcs)
            .map_err(|e| Error::io("serialising a derivation", e))?;
        Ok(proto::BuildDerivationRequest {
            // `StorePath::to_string()` on the C++ side: the base name.
            drv_path: self.drv_path.base_name().to_string(),
            drv,
            build_mode: 0,
            protocol: BUILD_PROTOCOL,
            assign_id,
            build_timeout: self.limits.build_timeout,
            max_silent_time: self.limits.max_silent_time,
        })
    }

    /// build.cc:`fillWant`. `drv_path` is the base name, as C++
    /// `StorePath::to_string` prints it.
    fn want(&self) -> proto::Want {
        proto::Want {
            drv_path: self.drv_path.base_name().to_string(),
            out_keys: self
                .drv
                .outputs
                .iter()
                .filter_map(|(name, o)| o.path(&self.drv.name, name).ok().flatten())
                .map(|p| format!("{}.narinfo", p.hash_part()))
                .collect(),
            inputs: self.input_srcs.iter().map(ToString::to_string).collect(),
            cp_hint_ms: 0,
            build_mode: 0,
            required_features: self.features.clone(),
            system: self.drv.platform.clone(),
        }
    }
}

/// One derivation through the scheduler (build.cc:`Run::resultFor`): a `Want`,
/// then `BuildDerivation` on the worker it names. A worker that bounces the
/// build sends it back to the scheduler, up to `reschedule-retries` times.
/// Returns the result and the RPCs it cost.
pub fn build(
    c: &Client,
    sched: &Sched,
    job: &Job,
    objects: &Objects,
    tx: &Sender<Event>,
    act: &Activity,
) -> Result<(BuildResult, usize)> {
    let mut calls = 0usize;
    let mut bounces = 0u32;
    // A refusal costs no call, so spending `reschedule-retries` on it would
    // fail the derivation with nothing attempted. Bounded like `Unplaceable`.
    let refuse_by = Instant::now() + sched.grace();
    loop {
        let (worker, assign_id, system) = match sched.place(job.want())? {
            // 2 = AlreadyValid.
            Answer::Cached => {
                return Ok((
                    BuildResult {
                        status: 2,
                        ..BuildResult::default()
                    },
                    calls,
                ));
            }
            Answer::Assigned {
                worker,
                assign_id,
                system,
            } => (worker, assign_id, system),
        };
        if let Some(wait) = sched.health.refusal(&worker) {
            let left = refuse_by.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Store(format!(
                    "'{}': waited {}s, and every worker the scheduler assigned turns builds away (last '{worker}')",
                    job.shown,
                    sched.grace().as_secs()
                )));
            }
            thread::sleep(wait.min(left));
            continue;
        }
        let at = Placement {
            worker: &worker,
            assign_id,
            system: &system,
        };
        match build_derivation(c, job, &at, objects, tx, act, &mut calls)? {
            Some(res) => {
                sched.health.worked(&worker);
                return Ok((res, calls));
            }
            None => {
                sched.health.bounced(&worker);
                bounces += 1;
                if bounces > c.cfg.reschedule_retries {
                    return Err(Error::Store(format!(
                        "'{}': gave up after {} reschedules",
                        job.shown, c.cfg.reschedule_retries
                    )));
                }
                thread::sleep(reschedule_pause(bounces));
            }
        }
    }
}

/// After the `n`th bounce: 1 s doubling to 30 s, 121 s over the default 8
/// reschedules. build.cc asks again at once, but a worker that crashed stays
/// placeable until the scheduler notices (42 s seen), and every bounce off it
/// is instant, so back-to-back asks spent the budget first. This is one
/// derivation's own backstop; `health` is what stops the whole batch walking
/// this ladder against the same address.
fn reschedule_pause(n: u32) -> Duration {
    Duration::from_secs((1u64 << n.saturating_sub(1).min(5)).min(30))
}

/// Where the scheduler put a build.
struct Placement<'a> {
    worker: &'a str,
    assign_id: u64,
    /// The worker's native system; empty from an older scheduler.
    system: &'a str,
}

/// build.cc:`buildAssigned`: `NOT_FOUND` means the worker lacks the `.drv`
/// closure, so upload it and ask once more. `None` when the worker bounced
/// the build and the scheduler must place it again.
fn build_derivation(
    c: &Client,
    job: &Job,
    at: &Placement,
    objects: &Objects,
    tx: &Sender<Event>,
    act: &Activity,
    calls: &mut usize,
) -> Result<Option<BuildResult>> {
    let req = job.request(at.assign_id)?;
    // build.cc:routingFor. The worker's own system beats the derivation's,
    // which may be `builtin` or an extra platform only some workers offer.
    let system = match at.system {
        "" => job.drv.platform.clone(),
        s => s.to_string(),
    };
    let mut headers = c.headers()?;
    headers.retain(|(k, _)| *k != "x-nix-system");
    headers.push(("x-nix-system", system));
    headers.push(("x-nix-features", job.features.join(",")));
    headers.push(("x-nix-worker", at.worker.to_string()));

    *calls += 1;
    let mut r = try_build_derivation(c, &req, &headers, &job.shown, tx, act);
    if matches!(&r, Err(s) if s.code() == tonic::Code::NotFound) {
        *calls += upload_closure(c, objects, job, &headers)? + 1;
        r = try_build_derivation(c, &req, &headers, &job.shown, tx, act);
    }
    match r {
        Ok(res) => Ok(Some(res)),
        Err(s) => match s.code() {
            // Superseded, not expected there (any more), worker draining or
            // gone, or died mid-stream.
            tonic::Code::Aborted
            | tonic::Code::FailedPrecondition
            | tonic::Code::Unavailable
            | tonic::Code::Unknown
            | tonic::Code::Internal => {
                errln!(
                    "{}: {}, asking the scheduler again",
                    job.shown,
                    first_line(s.message())
                );
                Ok(None)
            }
            _ => Err(c.status_error(&s, "BuildDerivation")),
        },
    }
}

/// `shown` is the derivation the events are for, which is not the one in
/// `req` when that one is resolved.
fn try_build_derivation(
    c: &Client,
    req: &proto::BuildDerivationRequest,
    headers: &Headers,
    shown: &StorePath,
    tx: &Sender<Event>,
    act: &Activity,
) -> result::Result<BuildResult, tonic::Status> {
    let mut stub = c.stub.clone();
    let req = c_request(req.clone(), headers);
    let mut stream =
        c.rt.block_on(async { stub.build_derivation(req).await })?
            .into_inner();
    let drv = shown.to_string();
    let mut res: Option<BuildResult> = None;
    while let Some(msg) = c.rt.block_on(stream.next()).transpose()? {
        match msg.event {
            Some(proto::build_derivation_chunk::Event::LogLine(line)) => {
                let l = String::from_utf8_lossy(&line);
                act.result(RES_BUILD_LOG_LINE, vec![l.trim_end_matches('\n').into()]);
                let _ = tx.send(Event::Log(Log {
                    drv_path: drv.clone(),
                    line,
                }));
            }
            // The call knows its derivation, so the phase is attributed the
            // way the daemon's `setPhase` result is.
            Some(proto::build_derivation_chunk::Event::Phase(phase)) => {
                let p = Phase::remote(drv.clone(), &phase);
                act.result(RES_SET_PHASE, vec![p.phase.as_str().into()]);
                let _ = tx.send(Event::Phase(p));
            }
            Some(proto::build_derivation_chunk::Event::Done(done)) => {
                res = Some(
                    BuildResult::read(&mut done.result.as_slice())
                        .map_err(|e| tonic::Status::internal(e.to_string()))?,
                );
            }
            None => {}
        }
    }
    res.ok_or_else(|| tonic::Status::internal("gRPC BuildDerivation stream ended without a result"))
}

/// What this run can re-send, by store path base name, so a `NOT_FOUND` retry
/// re-sends just the closure of one derivation (store.cc:`uploadDrvClosure`).
/// Everything this run registered is here; a path the store already had is not
/// ours to send again, and neither is a substituted source.
#[derive(Default)]
pub struct Objects {
    by_name: HashMap<String, Object>,
}

impl Objects {
    /// Remembers what an `AddMultipleToStore` carried.
    pub fn extend(&mut self, objects: &[&Object]) {
        for o in objects {
            self.by_name
                .insert(o.store_path().base_name().to_string(), (*o).clone());
        }
    }

    /// `roots` and everything they reference, references before referrers.
    fn closure<'a>(&'a self, roots: impl IntoIterator<Item = &'a StorePath>) -> Vec<&'a Object> {
        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut stack: Vec<(&str, bool)> = (roots.into_iter())
            .map(|p| (p.base_name(), false))
            .collect();
        while let Some((name, expanded)) = stack.pop() {
            let Some(o) = self.by_name.get(name) else {
                continue;
            };
            if expanded {
                out.push(o);
                continue;
            }
            if !seen.insert(o.store_path().base_name()) {
                continue;
            }
            stack.push((name, true));
            let references = match o {
                Object::Drv { references, .. }
                | Object::Source {
                    kind: SourceKind::Text { references },
                    ..
                } => references,
                Object::Closure { fetched, .. } => &fetched.info.references,
                _ => continue,
            };
            for r in references {
                stack.push((r.base_name(), false));
            }
        }
        out
    }
}

/// store.cc:`uploadDrvClosure`: `QueryValidPaths` on the closure with the same
/// routing headers, then `AddMultipleToStore` of what the worker lacks.
fn upload_closure(c: &Client, objects: &Objects, job: &Job, headers: &Headers) -> Result<usize> {
    let mut calls = 0;
    let closure = match &job.resolved {
        None => objects.closure([&job.drv_path]),
        Some(drv) => {
            // The `.drv` references its inputs, so the worker registers it
            // only when it holds them all. The ones this run did not upload
            // are what the farm built, maybe on another worker, or what the
            // store had from the start: the worker fetches those itself.
            let farm: Vec<String> = (job.input_srcs.iter())
                .filter(|p| !objects.by_name.contains_key(p.base_name()))
                .map(|p| p.base_name().to_string())
                .collect();
            if !farm.is_empty() {
                let req = proto::QueryValidPathsRequest {
                    paths: farm,
                    substitute: true,
                };
                let mut stub = c.stub.clone();
                c.rt.block_on(async { stub.query_valid_paths(c_request(req, headers)).await })
                    .map_err(|s| c.status_error(&s, "QueryValidPaths"))?;
                calls += 1;
            }
            let mut closure = objects.closure(&job.input_srcs);
            closure.push(drv);
            closure
        }
    };
    if closure.is_empty() {
        return Ok(calls);
    }
    let mut stub = c.stub.clone();
    let req = proto::QueryValidPathsRequest {
        paths: closure
            .iter()
            .map(|o| o.store_path().base_name().to_string())
            .collect(),
        substitute: false,
    };
    let valid: HashSet<String> =
        c.rt.block_on(async { stub.query_valid_paths(c_request(req, headers)).await })
            .map_err(|s| c.status_error(&s, "QueryValidPaths"))?
            .into_inner()
            .paths
            .into_iter()
            .collect();
    let missing: Vec<&Object> = closure
        .into_iter()
        .filter(|o| !valid.contains(o.store_path().base_name()))
        .collect();
    if missing.is_empty() {
        return Ok(calls + 1);
    }
    upload(c, &missing, headers)
        .map(|_| calls + 2)
        .map_err(|s| c.status_error(&s, "AddMultipleToStore"))
}

/// A `FetchNars` stream: one zstd stream across every path, flushed at each
/// frame, so a frame's decompressed bytes belong to `paths[path_index]`.
struct NarDecoder {
    dec: zstd::stream::raw::Decoder<'static>,
    buf: Vec<u8>,
}

impl NarDecoder {
    fn new() -> io::Result<NarDecoder> {
        Ok(NarDecoder {
            dec: zstd::stream::raw::Decoder::new()?,
            buf: vec![0; 1 << 20],
        })
    }

    /// Hands the decompressed bytes of one frame to `out`, a buffer at a
    /// time, so a frame that expands a lot is never held whole.
    fn feed(
        &mut self,
        data: &[u8],
        out: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut input = InBuffer::around(data);
        loop {
            let mut o = OutBuffer::around(&mut self.buf[..]);
            self.dec.run(&mut input, &mut o)?;
            let n = o.pos();
            if n > 0 {
                out(&self.buf[..n])?;
            }
            if input.pos() == data.len() && n < self.buf.len() {
                return Ok(());
            }
        }
    }
}

/// What `fetch_nars` hands the frames to, a piece at a time: the path index,
/// decompressed bytes, and whether the path's last frame ended.
type OnFrame<'a> = &'a mut dyn FnMut(usize, &[u8], bool) -> io::Result<()>;

/// `FetchNars(paths)`, frame by frame.
fn fetch_nars(c: &Client, paths: &[StorePath], on_frame: OnFrame<'_>) -> Result<()> {
    let headers = c.headers()?;
    let mut stub = c.stub.clone();
    let req = proto::FetchNarsRequest {
        paths: paths.iter().map(|p| p.base_name().to_string()).collect(),
    };
    let mut stream =
        c.rt.block_on(async { stub.fetch_nars(c_request(req, &headers)).await })
            .map_err(|s| c.status_error(&s, "FetchNars"))?
            .into_inner();
    let mut dec = NarDecoder::new().map_err(|e| Error::io("zstd", e))?;
    while let Some(frame) =
        c.rt.block_on(stream.next())
            .transpose()
            .map_err(|s| c.status_error(&s, "FetchNars"))?
    {
        let i = frame.path_index as usize;
        if i >= paths.len() {
            return Err(Error::Protocol(format!(
                "FetchNars sent a frame for path {i}, only {} were asked for",
                paths.len()
            )));
        }
        dec.feed(&frame.data, &mut |b| on_frame(i, b, false))
            .map_err(|e| Error::io("restoring a NAR", e))?;
        on_frame(i, &[], frame.eof).map_err(|e| Error::io("restoring a NAR", e))?;
    }
    Ok(())
}

/// `--fetch-to DIR`: the farm never copies outputs into a local store, so the
/// NARs come back over `FetchNars`. Each is spooled to an unnamed file beside
/// its destination, so the restore streams from disk instead of holding the
/// whole NAR in memory.
pub fn fetch_into_dir(
    c: &mut Client,
    paths: &[StorePath],
    dir: &Path,
    t: &mut Timings,
) -> Result<()> {
    t.calls += 1;
    let mut open: Option<(usize, File)> = None;
    fetch_nars(c, paths, &mut |i, bytes, eof| {
        if open.as_ref().is_none_or(|(j, _)| *j != i) {
            open = Some((i, tempfile::tempfile_in(dir)?));
        }
        open.as_mut().expect("opened").1.write_all(bytes)?;
        if eof {
            let (_, mut f) = open.take().expect("opened");
            f.rewind()?;
            return restore_path(&mut f, &dir.join(paths[i].base_name()));
        }
        Ok(())
    })
}

/// `root` and the derivations of its closure that `known` lacks, read from
/// the store. A dynamic derivation is the output of a build, so only the
/// farm holds it and the derivations that build made for it.
pub fn fetch_drvs(
    c: &mut Client,
    root: &StorePath,
    known: &dyn Fn(&StorePath) -> bool,
    t: &mut Timings,
) -> Result<Vec<Drv>> {
    let mut found: Vec<StorePath> = Vec::new();
    let mut seen: HashSet<StorePath> = HashSet::new();
    let mut queue = vec![root.clone()];
    while !queue.is_empty() {
        let batch: Vec<StorePath> = mem::take(&mut queue)
            .into_iter()
            .filter(|p| seen.insert(p.clone()))
            .collect();
        let infos = query_path_infos(c, &batch, t)?;
        for p in &batch {
            let Some(info) = infos.get(p) else {
                return Err(Error::Protocol(format!(
                    "'{p}' has no path info on '{}'",
                    c.cfg.authority
                )));
            };
            for r in &info.references {
                let r = StorePath::parse(r)?;
                if r.is_derivation() && !known(&r) && !seen.contains(&r) {
                    queue.push(r);
                }
            }
        }
        found.extend(batch);
    }
    let dir = tempfile::tempdir().map_err(|e| Error::io("cannot create a directory", e))?;
    fetch_into_dir(c, &found, dir.path(), t)?;
    found
        .into_iter()
        .map(|path| {
            let file = dir.path().join(path.base_name());
            let aterm = fs::read(&file)
                .map_err(|e| Error::io(format!("cannot read '{}'", file.display()), e))?;
            Ok(Drv {
                path,
                aterm: Arc::new(aterm),
                parsed: None,
                modulo: None,
            })
        })
        .collect()
}

/// Registers `paths` and their closure in the local nix-daemon so an out-link
/// points at a real local store path. The local daemon substitutes first: a
/// farm publishes outputs under the cache key, while a worker's path infos carry
/// only the worker's key. The rest comes from the remote: `QueryPathInfos` for
/// the closure, then `FetchNars` for what the local store lacks, written into
/// one `AddMultipleToStore` with each path's `ValidPathInfo`, signatures
/// included, so the daemon checks them as `nix copy --from` does.
pub fn register(
    c: &mut Client,
    paths: &[StorePath],
    conn: &mut Connection,
    on_event: &mut dyn FnMut(Event),
) -> Result<usize> {
    let names: Vec<String> = paths.iter().map(StorePath::to_string).collect();
    let local: HashSet<String> = conn
        .substitute_paths(&names, on_event)?
        .into_iter()
        .collect();
    let paths: Vec<StorePath> = paths
        .iter()
        .filter(|p| !local.contains(&p.to_string()))
        .cloned()
        .collect();
    if paths.is_empty() {
        return Ok(0);
    }
    let mut t = Timings::default();
    let infos = remote_closure(c, &paths, &mut t)?;
    let all: Vec<String> = infos.keys().map(StorePath::to_string).collect();
    let valid: HashSet<String> = conn
        .query_valid_paths(&all, on_event)?
        .into_iter()
        .collect();
    let ordered: Vec<StorePath> = topo_sort(&infos)
        .into_iter()
        .filter(|p| !valid.contains(&p.to_string()))
        .collect();
    if ordered.is_empty() {
        return Ok(0);
    }
    let n = ordered.len();
    let cref = &c;
    let infos_ref = &infos;
    let order = &ordered;
    let mut body = |w: &mut dyn Write| -> io::Result<()> {
        write_u64(w, n as u64)?;
        let mut started = vec![false; n];
        fetch_nars(cref, order, &mut |i, bytes, _eof| {
            if !started[i] {
                started[i] = true;
                infos_ref[&order[i]].write(w)?;
            }
            w.write_all(bytes)
        })
        .map_err(io::Error::other)
    };
    conn.add_multiple_to_store(false, &mut body, on_event)
        .map_err(|e| {
            Error::Protocol(format!(
                "{e}\nhint: '{}' publishes its outputs to a binary cache. The local daemon \
             checks their signatures, as `nix copy --from` does, so add the cache's public \
             key to `trusted-public-keys` in nix.conf, or use --no-link.",
                c.cfg.url()
            ))
        })?;
    Ok(n)
}

/// The closure of `paths` on the remote store, as path infos.
fn remote_closure(
    c: &mut Client,
    paths: &[StorePath],
    t: &mut Timings,
) -> Result<HashMap<StorePath, PathInfo>> {
    let mut infos: HashMap<StorePath, PathInfo> = HashMap::new();
    let mut queue: Vec<StorePath> = paths.to_vec();
    while !queue.is_empty() {
        let batch: Vec<StorePath> = mem::take(&mut queue)
            .into_iter()
            .filter(|p| !infos.contains_key(p))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if batch.is_empty() {
            break;
        }
        let got = query_path_infos(c, &batch, t)?;
        for p in &batch {
            let Some(info) = got.get(p) else {
                return Err(Error::Protocol(format!(
                    "'{p}' has no path info on '{}'",
                    c.cfg.authority
                )));
            };
            for r in &info.references {
                let rp = StorePath::parse(r)?;
                if !infos.contains_key(&rp) {
                    queue.push(rp);
                }
            }
            infos.insert(p.clone(), info.clone());
        }
    }
    Ok(infos)
}

#[cfg(test)]
mod tests {
    use crate::store::source::SourceOrigin;

    use super::*;

    use crate::build::backend::tests::every_timing;
    use crate::store::drv::DerivationOutput;
    use crate::store::hash::HashAlgo;
    use crate::store::path::IngestionMethod;

    #[test]
    fn upload_chunks_always_request_signature_checks() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let sent = Arc::new(AtomicU64::new(0));
        let mut ship = ChunkShip::new(tx, Arc::clone(&sent)).unwrap();
        let first = rx.try_recv().unwrap();
        assert!(first.check_sigs);
        assert!(!first.repair);
        assert!(first.data.is_empty());
        ship.flush().unwrap();
        assert!(rx.try_recv().is_err());
        let full = vec![7; CHUNK];
        ship.write_all(&full).unwrap();
        ship.write_all(b"tail").unwrap();
        ship.flush().unwrap();
        drop(ship);
        for expected in [&full[..], &b"tail"[..]] {
            let chunk = rx.blocking_recv().unwrap();
            assert!(chunk.check_sigs);
            assert!(!chunk.repair);
            assert_eq!(chunk.data, expected);
        }
        assert!(rx.blocking_recv().is_none());
        assert_eq!(sent.load(Ordering::Relaxed), (CHUNK + 4) as u64);
    }

    #[test]
    fn the_request_carries_the_build_limits() {
        let drv_path = StorePath::from_base_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x.drv").unwrap();
        let limits = Limits {
            build_timeout: 600,
            max_silent_time: 60,
        };
        let job = Job::new(drv_path, Derivation::default(), BTreeSet::new(), limits);
        let req = job.request(7).unwrap();
        assert_eq!((req.build_timeout, req.max_silent_time), (600, 60));
    }

    #[test]
    fn the_timings_report_with_every_line() {
        let t = Timings {
            common: every_timing(),
            drvs: 11,
            drvs_cached: 10,
            calls: 12,
        };
        assert_eq!(
            t.report(&Plan::default(), Duration::from_millis(9)),
            "plan: 0 sources, 0 drvs, 0.009s\n\
             connect: gRPC, trusted, 0.001s\n\
             query: 9 paths, 8 missing, 0.002s\n\
             resolve: 7 sources, 6 not from this eval, read from /nix/store, 0.003s\n\
             substitute: 5 paths left to the store, 0.004s\n\
             add: 4 paths, 3 bytes, 0.005s\n\
             build: 11 drvs, 10 already valid, 0.006s\n\
             outputs: 0.007s\n\
             fetch: 2 outputs, 0.008s\n\
             link: 1 out-links, 3 paths copied, 0.010s\n\
             grpc: 12 calls"
        );
    }

    #[test]
    fn a_local_upload_failure_beats_the_stream_ended_status() {
        let ended = || Err::<(), _>(tonic::Status::unavailable("gRPC stream ended"));
        let local = io::Error::other("source 'x' changed since evaluation");
        let e = upload_outcome(ended(), Err(local)).unwrap_err();
        assert!(e.message().contains("changed since evaluation"), "{e}");
        let e = upload_outcome(ended(), Err(closed())).unwrap_err();
        assert_eq!(e.code(), tonic::Code::Unavailable);
        assert!(upload_outcome(Ok(()), Ok(())).is_ok());
    }

    #[test]
    fn reschedules_back_off_past_a_dead_worker() {
        let p: Vec<u64> = (1..=8).map(|n| reschedule_pause(n).as_secs()).collect();
        assert_eq!(p, [1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(reschedule_pause(u32::MAX).as_secs(), 30);
    }

    fn info(name: &str, refs: &[&str]) -> PathInfo {
        PathInfo {
            path: StorePath::from_base_name(name).unwrap(),
            deriver: String::new(),
            nar_hash: "0".repeat(64),
            references: refs.iter().map(|r| format!("/nix/store/{r}")).collect(),
            registration_time: 0,
            nar_size: 0,
            ultimate: false,
            sigs: vec![],
            ca: String::new(),
        }
    }

    #[test]
    fn a_worker_retry_includes_the_retained_references_of_text_sources() {
        let path = |name| {
            StorePath::from_base_name(&format!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-{name}")).unwrap()
        };
        let leaf = path("leaf");
        let text = path("text");
        let drv = path("root.drv");
        let other = path("not-uploaded");
        let leaf_object = Object::source(
            leaf.clone(),
            SourceOrigin::text(b"leaf".to_vec(), BTreeSet::new()),
        )
        .unwrap();
        let text_object = Object::source(
            text.clone(),
            SourceOrigin::text(b"text".to_vec(), BTreeSet::from([leaf.clone(), other])),
        )
        .unwrap();
        let root = Object::drv(
            drv.clone(),
            Arc::new(Vec::new()),
            BTreeSet::from([text.clone()]),
        );
        let mut objects = Objects::default();
        objects.extend(&[&leaf_object, &text_object, &root]);
        assert_eq!(
            objects
                .closure([&drv])
                .iter()
                .map(|o| o.store_path())
                .collect::<Vec<_>>(),
            [&leaf, &text, &drv]
        );
    }

    #[test]
    fn topo_sort_puts_references_first() {
        let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
        let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
        let c = "cccccccccccccccccccccccccccccccc-c";
        let mut infos = HashMap::new();
        for i in [info(a, &[b]), info(b, &[c]), info(c, &[])] {
            infos.insert(i.path.clone(), i);
        }
        let order: Vec<String> = topo_sort(&infos)
            .into_iter()
            .map(|p| p.base_name().to_string())
            .collect();
        assert_eq!(order, vec![c.to_string(), b.to_string(), a.to_string()]);
    }

    #[test]
    fn a_self_reference_does_not_loop() {
        let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
        let mut infos = HashMap::new();
        let i = info(a, &[a]);
        infos.insert(i.path.clone(), i);
        assert_eq!(topo_sort(&infos).len(), 1);
    }

    #[test]
    fn required_features_come_from_the_env_or_structured_attrs() {
        let mut drv = Derivation::default();
        let out = StorePath::from_base_name("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-x").unwrap();
        (drv.outputs).insert("out".into(), DerivationOutput::InputAddressed(out));
        let want_features = |drv| {
            let path = StorePath::from_base_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x.drv").unwrap();
            Job::new(path, drv, BTreeSet::new(), Limits::default())
                .want()
                .required_features
        };
        drv.env_set("requiredSystemFeatures", b"kvm big-parallel kvm".to_vec());
        assert_eq!(want_features(drv.clone()), ["big-parallel", "kvm"]);
        let json = r#"{"requiredSystemFeatures":["kvm"]}"#;
        drv.structured_attrs = Some(json.into());
        assert_eq!(want_features(drv.clone()), ["kvm"]);
        drv.structured_attrs = Some("{".into());
        assert!(want_features(drv.clone()).is_empty());

        // A builder with `ca-derivations` off cannot build a floating
        // output, and it offers the feature only when it is on.
        let floating = DerivationOutput::CaFloating {
            method: IngestionMethod::Recursive,
            algo: HashAlgo::Sha256,
        };
        drv.outputs.insert("out".into(), floating);
        drv.structured_attrs = Some(json.into());
        assert_eq!(want_features(drv), ["ca-derivations", "kvm"]);
    }

    /// The farm builds the resolved derivation. The scheduler looks its
    /// outputs up in the cache, so the `Want` names the ones that got a
    /// path, and the batch keeps the name it asked for.
    #[test]
    fn a_resolved_job_asks_for_the_resolved_derivation() {
        let shown = StorePath::from_base_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x.drv").unwrap();
        let src = StorePath::from_base_name("cccccccccccccccccccccccccccccccc-dep").unwrap();
        let out = StorePath::from_base_name("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-x").unwrap();
        let drv = Derivation {
            name: "x".into(),
            outputs: [("out".into(), DerivationOutput::InputAddressed(out.clone()))].into(),
            input_srcs: [src.clone()].into(),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            ..Derivation::default()
        };
        let job = Job::resolved(shown.clone(), drv.clone(), Limits::default()).unwrap();
        assert_eq!(job.shown, shown);
        assert_eq!(job.drv_path, drv.drv_path().unwrap());
        assert_ne!(job.drv_path, shown);
        let want = job.want();
        assert_eq!(want.drv_path, job.drv_path.base_name());
        assert_eq!(want.out_keys, [format!("{}.narinfo", out.hash_part())]);
        assert_eq!(want.inputs, [src.to_string()]);
        assert_eq!(job.request(1).unwrap().drv_path, job.drv_path.base_name());

        // the worker gets the `.drv` on its NOT_FOUND, after the sources it
        // references that this run uploaded
        let source = Object::source(
            src.clone(),
            SourceOrigin::text(b"dep".to_vec(), BTreeSet::new()),
        )
        .unwrap();
        let mut objects = Objects::default();
        objects.extend(&[&source]);
        let Some(Object::Drv {
            path,
            aterm,
            references,
            ..
        }) = &job.resolved
        else {
            panic!("no .drv to upload");
        };
        assert_eq!((path, references), (&job.drv_path, &drv.input_srcs));
        assert_eq!(**aterm, drv.unparse().unwrap());
        let closure = objects.closure(&job.input_srcs);
        assert_eq!(closure.len(), 1);
        assert_eq!(closure[0].store_path(), &src);
    }
}
