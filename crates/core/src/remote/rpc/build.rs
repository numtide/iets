//! Typed client for `nix.build.v1.BuildService`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem;
use std::sync::Arc;

use buffa::MessageField;
use connectrpc::client::{BidiStream, SharedHttp2Connection};
use connectrpc::{ConnectError, StreamMessage};
use hyper::body::Incoming;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;

use super::build_proto::__buffa::view::oneof::build_finished::Outcome as OutcomeView;
use super::build_proto::__buffa::view::oneof::build_response::Message as RespMsgView;
use super::build_proto::PrunedNode;
use super::build_proto::build_request::Message as BuildReqMsg;
use super::build_proto::plan_build_request::Message as PlanReqMsg;
use super::build_proto::{
    self as bp, BuildHeader, BuildOptions, BuildRequest, BuildServiceClient, BuildTarget,
    FailureKind, GetBuilderInfoRequest, GraphBatch, PlanBuildRequest, SourceRef, StartTargets,
};
use super::store_proto::StorePathView;
use super::transport::Endpoint;
use super::{
    REPLY_TIMEOUT, SEND_QUEUE_CAPACITY, block_timeout, frame_limit, rpc_err as fmt_rpc_err,
    timeout_err as fmt_timeout_err,
};
use crate::build::backend::{Drv, Job, Status};
use crate::error::{Error, Result};
use crate::jobs::lower::{
    BATCH_TARGET_BYTES, ByteSlab, EVENT_OVERHEAD, HandleMaps, MAX_FRAME_BYTES, decode_store_path,
    encode_build_node, encode_outputs, encode_store_path, frame_size, modulo_bytes,
};
use crate::remote::event::{Event, Failed, Log, Phase, Started, Stopped};
use crate::remote::worker::{Missing, Options};
use crate::store::drv::{Derivation, DrvHash};
use crate::store::path::{StorePath, store_dir};
use crate::syntax::symbol::{FxHashMap, FxHashSet};

/// Capabilities reported by `BuildService.GetBuilderInfo`.
#[derive(Clone, Debug)]
pub(crate) struct BuilderCaps {
    pub(crate) supports_plan: bool,
    pub(crate) requires_input_derivations: bool,
    pub(crate) max_frame_bytes: usize,
}

/// Lazily parsed derivations reachable from a batch's targets, plus the subset
/// whose outputs are all already present in the store.
pub(crate) struct PreparedGraph {
    pub(crate) parsed: FxHashMap<StorePath, Arc<Derivation>>,
    pub(crate) modulo: FxHashMap<StorePath, Arc<DrvHash>>,
    pub(crate) pruned: FxHashSet<StorePath>,
}

/// Outcome of one `BuildService.Build` call.
pub(crate) struct BuildOutcome {
    pub(crate) statuses: HashMap<String, Status>,
    pub(crate) outputs: FxHashMap<String, BTreeMap<String, Option<String>>>,
}

/// Typed `BuildService` client over a shared HTTP/2 connection.
pub(crate) struct BuildClient {
    client: BuildServiceClient<SharedHttp2Connection>,
    url: String,
    caps: BuilderCaps,
    slab: ByteSlab,
}

impl BuildClient {
    pub(crate) async fn connect(
        endpoint: &Endpoint,
        transport: SharedHttp2Connection,
    ) -> Result<Self> {
        let url = format!("connect+{}", endpoint.display());
        let client = BuildServiceClient::new(transport, endpoint.client_config(MAX_FRAME_BYTES));
        let resp = timeout(
            REPLY_TIMEOUT,
            client.get_builder_info(GetBuilderInfoRequest::default()),
        )
        .await
        .map_err(|_| timeout_err(&url, "GetBuilderInfo"))?
        .map_err(|e| rpc_err(&url, "GetBuilderInfo", &e))?;
        let v = resp.view();
        let remote_dir = v.store_dir.unwrap_or_default();
        if remote_dir != store_dir() {
            return Err(Error::Usage(format!(
                "builder '{url}' uses store directory '{remote_dir}', expected '{}'",
                store_dir()
            )));
        }
        let max_frame_bytes = frame_limit("builder", &url, v.max_frame_bytes)?;
        Ok(Self {
            client,
            url,
            caps: BuilderCaps {
                supports_plan: v.supports_plan.unwrap_or(false),
                requires_input_derivations: v.requires_input_derivations.unwrap_or(false),
                max_frame_bytes,
            },
            slab: ByteSlab::default(),
        })
    }

    pub(crate) fn caps(&self) -> &BuilderCaps {
        &self.caps
    }

    /// Streams the typed derivation graph and executes `jobs`.
    pub(crate) fn build(
        &mut self,
        rt: &Runtime,
        jobs: &[Job],
        order: &[Drv],
        graph: &PreparedGraph,
        options: &Options,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<BuildOutcome> {
        let mut stream = block_timeout(rt, "builder", &self.url, "Build", self.client.build())?
            .map_err(|e| rpc_err(&self.url, "Build", &e))?;

        let header = BuildRequest {
            message: Some(BuildReqMsg::Header(Box::new(make_header(options)))),
        };
        send_bidi(rt, &self.url, &mut stream, header)?;
        let url = &self.url;
        let encoded = stream_graph(
            jobs,
            order,
            graph,
            self.caps.max_frame_bytes,
            &mut self.slab,
            &mut |batch| {
                send_bidi(
                    rt,
                    url,
                    &mut stream,
                    BuildRequest {
                        message: Some(BuildReqMsg::Graph(Box::new(batch))),
                    },
                )
            },
        )?;
        send_bidi(
            rt,
            &self.url,
            &mut stream,
            BuildRequest {
                message: Some(BuildReqMsg::Start(Box::new(StartTargets {
                    targets: encoded.targets,
                }))),
            },
        )?;
        stream.close_send();

        let target_handles = encoded.target_handles;
        let mut statuses = HashMap::with_capacity(jobs.len());
        let mut outputs = FxHashMap::default();
        outputs.reserve(jobs.len());

        // No per-frame timeout while waiting on a build: the server enforces
        // `timeout_secs` and `max_silent_secs`, and HTTP/2 keepalive PINGs
        // detect dead connections.
        while let Some(msg) = rt
            .block_on(stream.message::<bp::BuildResponse>())
            .map_err(|e| rpc_err(&self.url, "Build", &e))?
        {
            let msg: StreamMessage<bp::BuildResponse> = msg;
            match &msg.view().message {
                Some(RespMsgView::Started(s)) => {
                    let drv_path = lookup_drv(&encoded.by_handle, s.handle)?;
                    on_event(Event::Started(Started {
                        drv_path: drv_path.to_string(),
                    }));
                }
                Some(RespMsgView::Phase(p)) => {
                    let drv_path = lookup_drv(&encoded.by_handle, p.handle)?;
                    let phase = p.phase.unwrap_or_default();
                    on_event(Event::Phase(Phase::remote(drv_path.to_string(), phase)));
                }
                Some(RespMsgView::Log(l)) => {
                    let drv_path = match l.handle {
                        None | Some(0) => String::new(),
                        Some(h) => lookup_drv(&encoded.by_handle, Some(h))?.to_string(),
                    };
                    let data = l.data.unwrap_or_default();
                    let trimmed = data.strip_suffix(b"\n").unwrap_or(data);
                    for line in trimmed.split(|&b| b == b'\n') {
                        on_event(Event::Log(Log {
                            drv_path: drv_path.clone(),
                            line: line.to_vec(),
                        }));
                    }
                }
                Some(RespMsgView::Finished(f)) => {
                    let handle = f
                        .handle
                        .ok_or_else(|| Error::Protocol("BuildFinished is missing handle".into()))?;
                    let drv_path = lookup_drv(&encoded.by_handle, Some(handle))?.to_string();
                    match &f.outcome {
                        Some(OutcomeView::Success(ok)) => {
                            let mut map = BTreeMap::new();
                            for out in &ok.outputs {
                                let name = out.name.ok_or_else(|| {
                                    Error::Protocol("OutputPath is missing name".into())
                                })?;
                                let sp = out.store_path.as_option().ok_or_else(|| {
                                    Error::Protocol("OutputPath is missing store_path".into())
                                })?;
                                let path = decode_store_path(sp.digest, sp.name)?;
                                map.insert(name.to_string(), Some(path.to_string()));
                            }
                            if !map.is_empty() {
                                outputs.insert(drv_path.clone(), map);
                            }
                            on_event(Event::Stopped(Stopped {
                                drv_path: drv_path.clone(),
                                built: true,
                            }));
                            if target_handles.contains(&handle) {
                                statuses.insert(drv_path, Status::ok());
                            }
                        }
                        Some(OutcomeView::Failure(fail)) => {
                            let kind = fail.kind.and_then(|k| k.as_known());
                            let reason = fail
                                .message
                                .filter(|m| !m.is_empty())
                                .unwrap_or("build failed")
                                .to_string();
                            let exit = failure_exit(kind);
                            // Targets get their failure record from `statuses`;
                            // emitting `Event::Failed` too would count them twice.
                            if target_handles.contains(&handle) {
                                on_event(Event::Stopped(Stopped {
                                    drv_path: drv_path.clone(),
                                    built: false,
                                }));
                                statuses.insert(drv_path, Status::failed(reason, exit));
                            } else {
                                on_event(Event::Failed(Failed {
                                    drv_path: drv_path.clone(),
                                    reason,
                                }));
                                on_event(Event::Stopped(Stopped {
                                    drv_path,
                                    built: false,
                                }));
                            }
                        }
                        None => {
                            return Err(Error::Protocol("BuildFinished is missing outcome".into()));
                        }
                    }
                }
                Some(RespMsgView::Heartbeat(_) | RespMsgView::Progress(_)) | None => {}
            }
        }
        Ok(BuildOutcome { statuses, outputs })
    }

    /// Runs `BuildService.PlanBuild` for `--dry-run`.
    pub(crate) fn plan(
        &mut self,
        rt: &Runtime,
        jobs: &[Job],
        order: &[Drv],
        graph: &PreparedGraph,
        options: &Options,
    ) -> Result<Missing> {
        if !self.caps.supports_plan {
            return Err(Error::Usage(format!(
                "builder '{}' does not support --dry-run (supports_plan is false)",
                self.url
            )));
        }
        let (tx, rx) = mpsc::channel::<PlanBuildRequest>(SEND_QUEUE_CAPACITY);
        let client = self.client.clone();
        let task = rt.spawn(async move { client.plan_build(ReceiverStream::new(rx)).await });

        let url = &self.url;
        let send = |msg: PlanReqMsg| -> Result<()> {
            block_timeout(
                rt,
                "builder",
                url,
                "PlanBuild",
                tx.send(PlanBuildRequest { message: Some(msg) }),
            )?
            .map_err(|_| Error::Protocol(format!("builder '{url}' closed PlanBuild early")))
        };
        let slab = &mut self.slab;
        let send_res: Result<()> = (|| {
            send(PlanReqMsg::Header(Box::new(make_header(options))))?;
            let encoded = stream_graph(
                jobs,
                order,
                graph,
                self.caps.max_frame_bytes,
                slab,
                &mut |batch| send(PlanReqMsg::Graph(Box::new(batch))),
            )?;
            send(PlanReqMsg::Start(Box::new(StartTargets {
                targets: encoded.targets,
            })))
        })();
        drop(tx);

        let resp = block_timeout(rt, "builder", url, "PlanBuild", task)?
            .map_err(|e| Error::Protocol(format!("PlanBuild task failed: {e}")))?;
        if let Err(err) = send_res {
            if let Err(rpc) = resp {
                return Err(rpc_err(url, "PlanBuild", &rpc));
            }
            return Err(err);
        }
        let resp = resp.map_err(|e| rpc_err(url, "PlanBuild", &e))?;
        let v = resp.view();
        let decode_list = |list: &[StorePathView<'_>]| -> Result<Vec<String>> {
            list.iter()
                .map(|p| Ok(decode_store_path(p.digest, p.name)?.to_string()))
                .collect()
        };
        Ok(Missing {
            will_build: decode_list(&v.will_build)?,
            will_substitute: decode_list(&v.will_fetch)?,
            unknown: decode_list(&v.unknown)?,
            download_size: v.download_bytes.unwrap_or(0),
            nar_size: v.unpacked_bytes.unwrap_or(0),
        })
    }
}

struct StreamedGraph {
    targets: Vec<BuildTarget>,
    target_handles: FxHashSet<u32>,
    by_handle: FxHashMap<u32, String>,
}

/// Encodes and emits the subgraph reachable from `jobs` in `BATCH_TARGET_BYTES`
/// chunks without buffering the entire graph, stopping at `graph.pruned`.
fn stream_graph(
    jobs: &[Job],
    order: &[Drv],
    graph: &PreparedGraph,
    max_frame_bytes: usize,
    slab: &mut ByteSlab,
    on_batch: &mut dyn FnMut(GraphBatch) -> Result<()>,
) -> Result<StreamedGraph> {
    let mut reachable: FxHashSet<&StorePath> = FxHashSet::default();
    let mut stack: Vec<&StorePath> = jobs.iter().map(|j| &j.drv).collect();
    while let Some(p) = stack.pop() {
        if !reachable.insert(p) {
            continue;
        }
        let Some(drv) = graph.parsed.get(p) else {
            return Err(Error::Store(format!(
                "missing derivation '{p}' in build graph"
            )));
        };
        if graph.pruned.contains(p) {
            continue;
        }
        for dep in drv.input_drvs.keys() {
            if !reachable.contains(dep) {
                stack.push(dep);
            }
        }
    }

    let mut next_handle: u32 = 1;
    let mut alloc = || -> Result<u32> {
        let h = next_handle;
        next_handle = next_handle
            .checked_add(1)
            .ok_or_else(|| Error::Protocol("build graph handle overflow".into()))?;
        Ok(h)
    };

    let mut src_handles: FxHashMap<StorePath, u32> = FxHashMap::default();
    let mut drv_handles: FxHashMap<StorePath, u32> = FxHashMap::default();
    let mut by_handle: FxHashMap<u32, String> = FxHashMap::default();
    let mut cur = GraphBatch::default();
    let mut cur_bytes = 0usize;
    let is_empty =
        |b: &GraphBatch| b.sources.is_empty() && b.pruned.is_empty() && b.builds.is_empty();
    let mut reserve = |cur: &mut GraphBatch, cur_bytes: &mut usize, size: usize| -> Result<()> {
        if size > max_frame_bytes {
            return Err(Error::Protocol(format!(
                "build graph node ({size} bytes) exceeds the {max_frame_bytes}-byte frame limit"
            )));
        }
        if !is_empty(cur) && cur_bytes.saturating_add(size) > BATCH_TARGET_BYTES {
            on_batch(mem::take(cur))?;
            *cur_bytes = 0;
        }
        *cur_bytes += size;
        Ok(())
    };

    for entry in order {
        let path = &entry.path;
        if !reachable.contains(path) || drv_handles.contains_key(path) {
            continue;
        }
        let drv = &graph.parsed[path];
        let drv_path = encode_store_path(path, slab)?;
        let outputs = encode_outputs(drv, slab)?;
        let modulo = graph.modulo.get(path).and_then(|h| modulo_bytes(h, slab));
        if graph.pruned.contains(path) {
            let handle = alloc()?;
            drv_handles.insert(path.clone(), handle);
            by_handle.insert(handle, path.to_string());
            let node = PrunedNode {
                handle: Some(handle),
                derivation_path: MessageField::some(drv_path),
                hash_derivation_modulo: modulo,
                outputs,
            };
            reserve(&mut cur, &mut cur_bytes, frame_size(&node, EVENT_OVERHEAD))?;
            cur.pruned.push(node);
            continue;
        }
        for src in &drv.input_srcs {
            if src_handles.contains_key(src) {
                continue;
            }
            let sh = alloc()?;
            src_handles.insert(src.clone(), sh);
            let sp = encode_store_path(src, slab)?;
            let node = SourceRef {
                handle: Some(sh),
                store_path: MessageField::some(sp),
            };
            reserve(&mut cur, &mut cur_bytes, frame_size(&node, EVENT_OVERHEAD))?;
            cur.sources.push(node);
        }
        for dep in drv.input_drvs.keys() {
            if !drv_handles.contains_key(dep) {
                return Err(Error::Store(format!(
                    "derivation '{path}' references '{dep}' before it was emitted"
                )));
            }
        }
        let handle = alloc()?;
        let node = encode_build_node(
            handle,
            drv_path,
            drv,
            outputs,
            modulo,
            HandleMaps {
                sources: &src_handles,
                builds: &drv_handles,
            },
            slab,
        );
        drv_handles.insert(path.clone(), handle);
        by_handle.insert(handle, path.to_string());
        reserve(&mut cur, &mut cur_bytes, frame_size(&node, EVENT_OVERHEAD))?;
        cur.builds.push(node);
    }
    if !is_empty(&cur) {
        on_batch(cur)?;
    }

    let mut targets = Vec::with_capacity(jobs.len());
    let mut target_handles = FxHashSet::default();
    target_handles.reserve(jobs.len());
    for job in jobs {
        let handle = *drv_handles
            .get(&job.drv)
            .ok_or_else(|| Error::Store(format!("missing target derivation '{}'", job.drv)))?;
        let sorted: BTreeSet<&str> = job.outputs.iter().map(String::as_str).collect();
        target_handles.insert(handle);
        targets.push(BuildTarget {
            handle: Some(handle),
            outputs: sorted.into_iter().map(str::to_string).collect(),
        });
    }

    Ok(StreamedGraph {
        targets,
        target_handles,
        by_handle,
    })
}

/// Returns all declared output paths of `drv` when every output is statically
/// known (input-addressed or fixed-output), or `None` if `drv` cannot be
/// pruned by output existence alone.
pub(crate) fn prunable_outputs(drv: &Derivation) -> Result<Option<Vec<StorePath>>> {
    if drv.outputs.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(drv.outputs.len());
    for (name, o) in &drv.outputs {
        let Some(p) = o.path(&drv.name, name)? else {
            return Ok(None);
        };
        out.push(p);
    }
    Ok(Some(out))
}

fn make_header(options: &Options) -> BuildHeader {
    BuildHeader {
        store_dir: Some(store_dir().to_string()),
        options: MessageField::some(BuildOptions {
            cores: Some(options.cores),
            keep_going: Some(options.keep_going),
            keep_failed: Some(options.keep_failed),
            allow_fetch: Some(options.substitutes),
            fallback_to_build: Some(options.try_fallback),
            max_silent_secs: Some(options.max_silent_time),
            timeout_secs: Some(options.build_timeout),
            check: None,
            force_rebuild: None,
            stream_logs: Some(true),
        }),
        idempotency_key: None,
    }
}

fn send_bidi(
    rt: &Runtime,
    url: &str,
    stream: &mut BidiStream<Incoming, BuildRequest, bp::BuildResponseView<'static>>,
    req: BuildRequest,
) -> Result<()> {
    block_timeout(rt, "builder", url, "Build", stream.send(req))?
        .map_err(|e| rpc_err(url, "Build", &e))
}

fn lookup_drv(by_handle: &FxHashMap<u32, String>, handle: Option<u32>) -> Result<&str> {
    let h = handle.ok_or_else(|| Error::Protocol("build event is missing handle".into()))?;
    by_handle
        .get(&h)
        .map(String::as_str)
        .ok_or_else(|| Error::Protocol(format!("build event named unknown handle {h}")))
}

fn failure_exit(kind: Option<FailureKind>) -> i32 {
    match kind {
        Some(
            FailureKind::FAILURE_KIND_PERMANENT
            | FailureKind::FAILURE_KIND_TRANSIENT
            | FailureKind::FAILURE_KIND_DEPENDENCY_FAILED
            | FailureKind::FAILURE_KIND_OOM_KILLED,
        ) => 100,
        Some(FailureKind::FAILURE_KIND_TIMED_OUT) => 101,
        Some(FailureKind::FAILURE_KIND_HASH_MISMATCH) => 102,
        Some(FailureKind::FAILURE_KIND_NOT_DETERMINISTIC) => 104,
        _ => 1,
    }
}

fn rpc_err(url: &str, rpc: &str, err: &ConnectError) -> Error {
    fmt_rpc_err("builder", url, rpc, err)
}

fn timeout_err(url: &str, rpc: &str) -> Error {
    fmt_timeout_err("builder", url, rpc)
}
