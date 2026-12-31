use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::mem;
use std::str;
use std::sync::Arc;

use buffa::MessageField;
use buffa::bytes::Bytes;
use connectrpc::{
    ConnectError, Encodable, InboundStream, RequestContext, Response, ServiceRequest,
    ServiceResult, ServiceStream,
};
use futures::StreamExt;
use iets_core::log::MISMATCH;
use iets_core::remote::event::Event;
use iets_core::remote::plan::Object;
use iets_core::remote::rpc::MAX_FRAME_BYTES;
use iets_core::remote::rpc::build_proto::build_finished::Outcome as FinishedOutcome;
use iets_core::remote::rpc::build_proto::build_request::Message as BuildReqMsg;
use iets_core::remote::rpc::build_proto::build_response::Message as BuildRespMsg;
use iets_core::remote::rpc::build_proto::output::Kind as OutputKind;
use iets_core::remote::rpc::build_proto::plan_build_request::Message as PlanReqMsg;
use iets_core::remote::rpc::build_proto::{
    self as bp, BuildFailure, BuildFinished, BuildHeader, BuildLog, BuildNode, BuildOptions,
    BuildPhase, BuildResponse, BuildService, BuildStarted, BuildSuccess, BuildTarget, FailureKind,
    GetBuilderInfoResponse, GraphBatch, OutputPath, OutputSelection, PlanBuildResponse,
    SuccessKind,
};
use iets_core::remote::worker::wire::{write_object, write_u64};
use iets_core::remote::worker::{BuildMode, BuildResult, Connection, Options};
use iets_store::drv::{Derivation, DerivationOutput, InputNode, STRUCTURED_ATTRS_ENV};
use iets_store::path::{StorePath, store_dir};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::codec::{
    daemon_err, decode_digest, decode_hash_algo, decode_method, decode_store_path,
    encode_store_path, parse_daemon_path,
};
use crate::daemon::{CancelSlot, DaemonPool};

const EVENT_QUEUE_CAP: usize = 64;

pub struct BridgeBuilder {
    pool: Arc<DaemonPool>,
}

impl BridgeBuilder {
    pub fn new(pool: Arc<DaemonPool>) -> Self {
        Self { pool }
    }
}

struct ParsedPreamble {
    options: Options,
    mode: BuildMode,
    stream_logs: bool,
    batches: Vec<GraphBatch>,
    targets: Vec<BuildTarget>,
}

#[derive(Default)]
struct Preamble {
    header: Option<BuildHeader>,
    batches: Vec<GraphBatch>,
    targets: Option<Vec<BuildTarget>>,
}

impl Preamble {
    fn push_header(&mut self, h: BuildHeader) -> Result<(), ConnectError> {
        if self.header.is_some() {
            return Err(ConnectError::invalid_argument("duplicate BuildHeader"));
        }
        let got = h.store_dir.as_deref().unwrap_or_default();
        if got != store_dir() {
            return Err(ConnectError::invalid_argument(format!(
                "store_dir mismatch: got '{got}', expected '{}'",
                store_dir()
            )));
        }
        self.header = Some(h);
        Ok(())
    }

    fn push_graph(&mut self, batch: GraphBatch) -> Result<(), ConnectError> {
        if self.header.is_none() || self.targets.is_some() {
            return Err(ConnectError::invalid_argument(
                "GraphBatch must follow BuildHeader and precede StartTargets",
            ));
        }
        self.batches.push(batch);
        Ok(())
    }

    fn push_start(&mut self, targets: Vec<BuildTarget>) -> Result<(), ConnectError> {
        if self.header.is_none() || self.targets.is_some() {
            return Err(ConnectError::invalid_argument(
                "StartTargets must appear once after BuildHeader",
            ));
        }
        self.targets = Some(targets);
        Ok(())
    }

    fn finish(self, rpc: &str) -> Result<ParsedPreamble, ConnectError> {
        let header = self
            .header
            .ok_or_else(|| ConnectError::invalid_argument(format!("{rpc} missing BuildHeader")))?;
        let targets = self
            .targets
            .ok_or_else(|| ConnectError::invalid_argument(format!("{rpc} missing StartTargets")))?;
        let (options, mode, stream_logs) = parse_options(header.options.as_option());
        Ok(ParsedPreamble {
            options,
            mode,
            stream_logs,
            batches: self.batches,
            targets,
        })
    }
}

impl BuildService for BridgeBuilder {
    async fn get_builder_info<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, bp::GetBuilderInfoRequest>,
    ) -> ServiceResult<impl Encodable<GetBuilderInfoResponse> + Send + use<'a>> {
        Ok(Response::new(GetBuilderInfoResponse {
            store_dir: Some(store_dir().to_string()),
            platforms: Vec::new(),
            features: Vec::new(),
            supports_plan: Some(true),
            max_frame_bytes: Some(u64::try_from(MAX_FRAME_BYTES).unwrap_or(u64::MAX)),
            requires_input_derivations: Some(true),
        }))
    }

    async fn build(
        &self,
        _ctx: RequestContext,
        mut requests: InboundStream<bp::BuildRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<BuildResponse> + Send + use<>>> {
        let pool = Arc::clone(&self.pool);
        let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAP);
        tokio::spawn(async move {
            if let Err(e) = drive_build(pool, &mut requests, &tx).await {
                let _ = tx.send(Err(e)).await;
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn plan_build<'a>(
        &'a self,
        _ctx: RequestContext,
        mut requests: InboundStream<bp::PlanBuildRequest>,
    ) -> ServiceResult<impl Encodable<PlanBuildResponse> + Send + use<'a>> {
        let mut pre = Preamble::default();
        while let Some(item) = requests.next().await {
            match item?.to_owned_message().message {
                Some(PlanReqMsg::Header(h)) => pre.push_header(*h)?,
                Some(PlanReqMsg::Graph(b)) => pre.push_graph(*b)?,
                Some(PlanReqMsg::Start(s)) => pre.push_start(s.targets)?,
                None => {}
            }
        }
        let pre = pre.finish("PlanBuild")?;
        let resp = self
            .pool
            .run_with_options(pre.options, CancelSlot::default(), move |conn| {
                let mut graph = Graph::from_batches(pre.batches)?;
                let resolved = graph.resolve_targets(&pre.targets)?;
                let mut query = Vec::new();
                for (handle, outs) in &resolved {
                    let node = &graph.nodes[handle];
                    if node.build.is_some() {
                        query.push(derived_path(&node.path, outs));
                    } else {
                        for sp in selected_static_outputs(&node.outputs, outs)? {
                            query.push(sp.to_string());
                        }
                    }
                }
                register_drvs(conn, &mut graph)?;
                if query.is_empty() {
                    return Ok(PlanBuildResponse {
                        download_bytes: Some(0),
                        unpacked_bytes: Some(0),
                        ..PlanBuildResponse::default()
                    });
                }
                let missing = conn
                    .query_missing(&query, &mut |_| {})
                    .map_err(daemon_err)?;
                let enc = |list: &[String]| -> Result<Vec<_>, ConnectError> {
                    list.iter()
                        .map(|s| parse_daemon_path(s, "path").and_then(|p| encode_store_path(&p)))
                        .collect()
                };
                Ok(PlanBuildResponse {
                    will_build: enc(&missing.will_build)?,
                    will_fetch: enc(&missing.will_substitute)?,
                    unknown: enc(&missing.unknown)?,
                    download_bytes: Some(missing.download_size),
                    unpacked_bytes: Some(missing.nar_size),
                })
            })
            .await?;
        Ok(Response::new(resp))
    }
}

async fn drive_build(
    pool: Arc<DaemonPool>,
    requests: &mut InboundStream<bp::BuildRequest>,
    tx: &mpsc::Sender<Result<BuildResponse, ConnectError>>,
) -> Result<(), ConnectError> {
    let mut pre = Preamble::default();
    while let Some(item) = requests.next().await {
        match item?.to_owned_message().message {
            Some(BuildReqMsg::Header(h)) => pre.push_header(*h)?,
            Some(BuildReqMsg::Graph(b)) => pre.push_graph(*b)?,
            Some(BuildReqMsg::Start(s)) => {
                pre.push_start(s.targets)?;
                break;
            }
            Some(BuildReqMsg::Cancel(_)) => {
                return Err(ConnectError::invalid_argument(
                    "CancelTargets received before StartTargets",
                ));
            }
            Some(BuildReqMsg::Heartbeat(_)) | None => {}
        }
    }

    let pre = pre.finish("Build")?;
    let target_handles: Vec<u32> = pre.targets.iter().filter_map(|t| t.handle).collect();

    let cancel = CancelSlot::default();
    let inner_cancel = cancel.clone();
    let worker_tx = tx.clone();
    let worker = pool.run_with_options(pre.options, cancel.clone(), move |conn| {
        let mut graph = Graph::from_batches(pre.batches)?;
        let resolved = graph.resolve_targets(&pre.targets)?;
        run_build(
            conn,
            &mut graph,
            &resolved,
            pre.mode,
            pre.stream_logs,
            &worker_tx,
            &inner_cancel,
        )
    });
    tokio::pin!(worker);

    let mut inbound_open = true;
    let mut cancelled_by_client = false;
    let res = loop {
        tokio::select! {
            biased;
            () = tx.closed() => {
                cancel.cancel();
                let _ = worker.await;
                return Ok(());
            }
            res = &mut worker => break res,
            msg = requests.next(), if inbound_open => {
                match msg {
                    Some(Ok(item)) => match item.to_owned_message().message {
                        Some(BuildReqMsg::Cancel(c)) => {
                            if c.handles.iter().any(|h| target_handles.contains(h)) {
                                cancelled_by_client = true;
                                cancel.cancel();
                            }
                        }
                        Some(BuildReqMsg::Heartbeat(_)) | None => {}
                        Some(_) => {
                            cancel.cancel();
                            return Err(ConnectError::invalid_argument(
                                "unexpected message after StartTargets",
                            ));
                        }
                    },
                    Some(Err(e)) => {
                        cancel.cancel();
                        return Err(e);
                    }
                    None => inbound_open = false,
                }
            }
        }
    };

    if cancelled_by_client {
        return Err(ConnectError::canceled("build canceled by client"));
    }
    res
}

fn run_build(
    conn: &mut Connection,
    graph: &mut Graph,
    targets: &[(u32, Vec<String>)],
    mode: BuildMode,
    stream_logs: bool,
    tx: &mpsc::Sender<Result<BuildResponse, ConnectError>>,
    cancel: &CancelSlot,
) -> Result<(), ConnectError> {
    let mut daemon_targets = Vec::new();
    let mut pruned_targets: Vec<(u32, Vec<String>)> = Vec::new();
    for (handle, outs) in targets {
        let node = &graph.nodes[handle];
        if node.build.is_none() && mode == BuildMode::Normal {
            let wanted = selected_static_outputs(&node.outputs, outs)?
                .into_iter()
                .map(StorePath::to_string)
                .collect();
            pruned_targets.push((*handle, wanted));
        } else {
            daemon_targets.push(derived_path(&node.path, outs));
        }
    }

    register_drvs(conn, graph)?;

    if !pruned_targets.is_empty() {
        let check_paths: Vec<String> = pruned_targets
            .iter()
            .flat_map(|(_, wanted)| wanted.iter().cloned())
            .collect();
        let valid: HashSet<String> = conn
            .query_valid_paths(&check_paths, &mut |_| {})
            .map_err(daemon_err)?
            .into_iter()
            .collect();
        for (handle, wanted) in pruned_targets {
            let node = &graph.nodes[&handle];
            let outcome = match wanted.iter().find(|sp| !valid.contains(*sp)) {
                None => FinishedOutcome::Success(BuildSuccess {
                    kind: Some(SuccessKind::SUCCESS_KIND_ALREADY_PRESENT.into()),
                    outputs: encode_output_map(&node.outputs)?,
                }),
                Some(sp) => FinishedOutcome::Failure(BuildFailure {
                    kind: Some(FailureKind::FAILURE_KIND_INPUT_MISSING.into()),
                    message: Some(format!(
                        "pruned derivation '{}' output '{sp}' is missing from the store",
                        node.path
                    )),
                }),
            };
            if !send_build(
                tx,
                BuildRespMsg::Finished(BuildFinished {
                    handle: Some(handle),
                    outcome: Some(outcome),
                }),
            ) {
                return Ok(());
            }
        }
    }

    if daemon_targets.is_empty() {
        return Ok(());
    }

    let mut on_event = |ev: Event| {
        let msg = match ev {
            Event::Started(s) => graph
                .by_drv_path
                .get(&s.drv_path)
                .map(|&h| BuildRespMsg::Started(BuildStarted { handle: Some(h) })),
            Event::Phase(p) => graph.by_drv_path.get(&p.drv_path).map(|&h| {
                BuildRespMsg::Phase(BuildPhase {
                    handle: Some(h),
                    phase: Some(p.phase),
                })
            }),
            Event::Log(mut l) if stream_logs => {
                let handle = if l.drv_path.is_empty() {
                    0
                } else {
                    graph.by_drv_path.get(&l.drv_path).copied().unwrap_or(0)
                };
                l.line.push(b'\n');
                Some(BuildRespMsg::Log(BuildLog {
                    handle: Some(handle),
                    data: Some(Bytes::from(l.line)),
                }))
            }
            Event::Log(_) | Event::Failed(_) | Event::Stopped(_) => None,
        };
        if let Some(m) = msg
            && !send_build(tx, m)
        {
            cancel.cancel();
        }
    };

    let results = conn
        .build_paths_with_results_mode(&daemon_targets, mode, &mut on_event)
        .map_err(daemon_err)?;

    for res in results {
        let drv_str = res.path.split('!').next().unwrap_or(&res.path);
        let Some(&handle) = graph.by_drv_path.get(drv_str) else {
            continue;
        };
        let outcome = if let Some(kind) = map_success(res.status) {
            let outputs = resolve_outputs(conn, &graph.nodes[&handle].outputs, drv_str)?;
            FinishedOutcome::Success(BuildSuccess {
                kind: Some(kind.into()),
                outputs,
            })
        } else {
            FinishedOutcome::Failure(BuildFailure {
                kind: Some(map_failure(res.status, &res.msg).into()),
                message: Some(res.msg),
            })
        };
        if !send_build(
            tx,
            BuildRespMsg::Finished(BuildFinished {
                handle: Some(handle),
                outcome: Some(outcome),
            }),
        ) {
            return Ok(());
        }
    }
    Ok(())
}

fn send_build(tx: &mpsc::Sender<Result<BuildResponse, ConnectError>>, msg: BuildRespMsg) -> bool {
    tx.blocking_send(Ok(BuildResponse { message: Some(msg) }))
        .is_ok()
}

fn resolve_outputs(
    conn: &mut Connection,
    declared: &BTreeMap<String, Option<StorePath>>,
    drv_str: &str,
) -> Result<Vec<OutputPath>, ConnectError> {
    if declared.values().all(Option::is_some) {
        return encode_output_map(declared);
    }
    let map = conn
        .query_derivation_output_map(drv_str, &mut |_| {})
        .map_err(daemon_err)?;
    let mut out = Vec::with_capacity(map.len());
    for (name, path) in map {
        if let Some(p) = path {
            let sp = parse_daemon_path(&p, "output path")?;
            out.push(OutputPath {
                name: Some(name),
                store_path: MessageField::some(encode_store_path(&sp)?),
            });
        }
    }
    Ok(out)
}

fn encode_output_map(
    outputs: &BTreeMap<String, Option<StorePath>>,
) -> Result<Vec<OutputPath>, ConnectError> {
    outputs
        .iter()
        .filter_map(|(name, path)| {
            path.as_ref().map(|sp| {
                Ok(OutputPath {
                    name: Some(name.clone()),
                    store_path: MessageField::some(encode_store_path(sp)?),
                })
            })
        })
        .collect()
}

fn selected_static_outputs<'a>(
    outputs: &'a BTreeMap<String, Option<StorePath>>,
    wanted: &[String],
) -> Result<Vec<&'a StorePath>, ConnectError> {
    if wanted.is_empty() {
        return outputs
            .iter()
            .map(|(name, p)| {
                p.as_ref().ok_or_else(|| {
                    ConnectError::failed_precondition(format!(
                        "pruned output '{name}' has no static store path"
                    ))
                })
            })
            .collect();
    }
    wanted
        .iter()
        .map(|name| {
            outputs.get(name).and_then(Option::as_ref).ok_or_else(|| {
                ConnectError::invalid_argument(format!(
                    "pruned derivation has no static output '{name}'"
                ))
            })
        })
        .collect()
}

/// Uploads missing `.drv`s in topological order and drops their ATerm buffers
/// so they do not stay resident while `nix-daemon` builds.
fn register_drvs(conn: &mut Connection, graph: &mut Graph) -> Result<(), ConnectError> {
    graph.sources.clear();
    let order = mem::take(&mut graph.build_order);
    if order.is_empty() {
        return Ok(());
    }
    let mut probe = BTreeSet::new();
    for &h in &order {
        if let Some(node) = graph.nodes.get(&h)
            && let Some(spec) = &node.build
        {
            probe.insert(&node.path);
            probe.extend(&spec.input_pruned);
        }
    }
    let probe_vec: Vec<String> = probe.into_iter().map(StorePath::to_string).collect();
    let valid: HashSet<StorePath> = conn
        .query_valid_paths(&probe_vec, &mut |_| {})
        .map_err(daemon_err)?
        .into_iter()
        .filter_map(|s| StorePath::parse(&s).ok())
        .collect();

    let mut missing = Vec::new();
    for h in order {
        let Some(node) = graph.nodes.get_mut(&h) else {
            continue;
        };
        let Some(spec) = node.build.take() else {
            continue;
        };
        if valid.contains(&node.path) {
            continue;
        }
        for dep in &spec.input_pruned {
            if !valid.contains(dep) {
                return Err(ConnectError::failed_precondition(format!(
                    "pruned derivation '{dep}' is not present in nix-daemon; \
                     cannot register downstream derivation '{}' without its input .drv",
                    node.path
                )));
            }
        }
        missing.push(Object::drv(
            node.path.clone(),
            Arc::new(spec.aterm),
            spec.references,
        ));
    }
    if missing.is_empty() {
        return Ok(());
    }

    let count = u64::try_from(missing.len()).unwrap_or(u64::MAX);
    let dont_check_sigs = conn.trusted == Some(true);
    conn.add_multiple_to_store(
        dont_check_sigs,
        &mut |w| {
            write_u64(w, count)?;
            for obj in &missing {
                write_object(w, obj)?;
            }
            Ok(())
        },
        &mut |_| {},
    )
    .map_err(daemon_err)
}

fn parse_options(raw: Option<&BuildOptions>) -> (Options, BuildMode, bool) {
    let mut opts = Options::default();
    let Some(raw) = raw else {
        return (opts, BuildMode::Normal, true);
    };
    if let Some(v) = raw.cores {
        opts.cores = v;
    }
    if let Some(v) = raw.keep_going {
        opts.keep_going = v;
    }
    if let Some(v) = raw.keep_failed {
        opts.keep_failed = v;
    }
    if let Some(v) = raw.allow_fetch {
        opts.substitutes = v;
    }
    if let Some(v) = raw.fallback_to_build {
        opts.try_fallback = v;
    }
    if let Some(v) = raw.max_silent_secs {
        opts.max_silent_time = v;
    }
    if let Some(v) = raw.timeout_secs {
        opts.build_timeout = v;
        opts.overrides.push(("timeout".into(), v.to_string()));
    }
    let mode = if raw.check == Some(true) {
        BuildMode::Check
    } else if raw.force_rebuild == Some(true) {
        BuildMode::Repair
    } else {
        BuildMode::Normal
    };
    (opts, mode, raw.stream_logs.unwrap_or(true))
}

fn derived_path(drv: &StorePath, outputs: &[String]) -> String {
    if outputs.is_empty() {
        format!("{drv}!*")
    } else {
        format!("{drv}!{}", outputs.join(","))
    }
}

/// Maps Nix's `BuildResult::Status` (common-protocol.cc:buildResultStatusTable).
fn map_success(status: u64) -> Option<SuccessKind> {
    match status {
        BuildResult::BUILT => Some(SuccessKind::SUCCESS_KIND_BUILT),
        BuildResult::SUBSTITUTED => Some(SuccessKind::SUCCESS_KIND_FETCHED),
        BuildResult::ALREADY_VALID | BuildResult::RESOLVES_TO_ALREADY_VALID => {
            Some(SuccessKind::SUCCESS_KIND_ALREADY_PRESENT)
        }
        _ => None,
    }
}

fn map_failure(status: u64, msg: &str) -> FailureKind {
    match status {
        BuildResult::PERMANENT_FAILURE
        | BuildResult::INPUT_REJECTED
        | BuildResult::CACHED_FAILURE
        | BuildResult::LOG_LIMIT_EXCEEDED => FailureKind::FAILURE_KIND_PERMANENT,
        BuildResult::OUTPUT_REJECTED if msg.contains(MISMATCH) => {
            FailureKind::FAILURE_KIND_HASH_MISMATCH
        }
        BuildResult::OUTPUT_REJECTED => FailureKind::FAILURE_KIND_OUTPUT_REJECTED,
        BuildResult::TRANSIENT_FAILURE | BuildResult::NO_SUBSTITUTERS => {
            FailureKind::FAILURE_KIND_TRANSIENT
        }
        BuildResult::TIMED_OUT => FailureKind::FAILURE_KIND_TIMED_OUT,
        BuildResult::DEPENDENCY_FAILED => FailureKind::FAILURE_KIND_DEPENDENCY_FAILED,
        BuildResult::NOT_DETERMINISTIC => FailureKind::FAILURE_KIND_NOT_DETERMINISTIC,
        _ => FailureKind::FAILURE_KIND_INTERNAL,
    }
}

struct BuildSpec {
    aterm: Vec<u8>,
    references: BTreeSet<StorePath>,
    input_pruned: Vec<StorePath>,
}

struct Node {
    path: StorePath,
    outputs: BTreeMap<String, Option<StorePath>>,
    build: Option<BuildSpec>,
}

#[derive(Default)]
struct Graph {
    sources: HashMap<u32, StorePath>,
    nodes: HashMap<u32, Node>,
    build_order: Vec<u32>,
    by_drv_path: HashMap<String, u32>,
}

impl Graph {
    fn from_batches(batches: Vec<GraphBatch>) -> Result<Self, ConnectError> {
        let mut graph = Self::default();
        for batch in batches {
            graph.add_batch(batch)?;
        }
        Ok(graph)
    }

    fn check_fresh(&self, handle: Option<u32>, kind: &str) -> Result<u32, ConnectError> {
        let h = handle.filter(|&h| h != 0).ok_or_else(|| {
            ConnectError::invalid_argument(format!("{kind} requires a non-zero handle"))
        })?;
        if self.sources.contains_key(&h) || self.nodes.contains_key(&h) {
            return Err(ConnectError::invalid_argument(format!(
                "duplicate graph handle {h}"
            )));
        }
        Ok(h)
    }

    fn add_batch(&mut self, batch: GraphBatch) -> Result<(), ConnectError> {
        for src in batch.sources {
            let h = self.check_fresh(src.handle, "SourceRef")?;
            self.sources
                .insert(h, decode_store_path(src.store_path.as_option())?);
        }
        for p in batch.pruned {
            let h = self.check_fresh(p.handle, "PrunedNode")?;
            let path = decode_store_path(p.derivation_path.as_option())?;
            let drv_name = Derivation::name_from_path(&path)
                .map_err(|e| ConnectError::invalid_argument(e.to_string()))?;
            let (_, outputs) = decode_outputs(drv_name, &p.outputs)?;
            self.by_drv_path.insert(path.to_string(), h);
            self.nodes.insert(
                h,
                Node {
                    path,
                    outputs,
                    build: None,
                },
            );
        }
        for b in batch.builds {
            let h = self.check_fresh(b.handle, "BuildNode")?;
            let node = self.reconstruct_build(b)?;
            self.by_drv_path.insert(node.path.to_string(), h);
            self.nodes.insert(h, node);
            self.build_order.push(h);
        }
        Ok(())
    }

    fn reconstruct_build(&self, node: BuildNode) -> Result<Node, ConnectError> {
        let path = decode_store_path(node.derivation_path.as_option())?;
        let name = Derivation::name_from_path(&path)
            .map_err(|e| ConnectError::invalid_argument(e.to_string()))?
            .to_string();
        let (drv_outputs, static_outputs) = decode_outputs(&name, &node.outputs)?;

        let mut input_srcs = BTreeSet::new();
        for sh in node.input_source_handles {
            let sp = self.sources.get(&sh).ok_or_else(|| {
                ConnectError::invalid_argument(format!(
                    "BuildNode '{path}' references unknown source handle {sh}"
                ))
            })?;
            input_srcs.insert(sp.clone());
        }

        let mut input_drvs = BTreeMap::new();
        let mut input_pruned = Vec::new();
        for ib in node.input_builds {
            let dh = ib
                .handle
                .ok_or_else(|| ConnectError::invalid_argument("InputBuild is missing handle"))?;
            let dep = self.nodes.get(&dh).ok_or_else(|| {
                ConnectError::invalid_argument(format!(
                    "BuildNode '{path}' references unknown build handle {dh}"
                ))
            })?;
            if dep.build.is_none() {
                input_pruned.push(dep.path.clone());
            }
            let sel = ib
                .selection
                .as_option()
                .ok_or_else(|| ConnectError::invalid_argument("InputBuild is missing selection"))?;
            input_drvs.insert(dep.path.clone(), decode_selection(sel)?);
        }

        let platform = node
            .platform
            .ok_or_else(|| ConnectError::invalid_argument("BuildNode is missing platform"))?;
        let builder = str::from_utf8(
            node.builder
                .as_deref()
                .ok_or_else(|| ConnectError::invalid_argument("BuildNode is missing builder"))?,
        )
        .map_err(|_| ConnectError::invalid_argument("BuildNode builder is not valid UTF-8"))?
        .to_string();
        let args = node.args.into_iter().map(|a| a.to_vec()).collect();

        let structured_attrs = node
            .structured_attrs_json
            .as_deref()
            .map(|b| {
                str::from_utf8(b).map(str::to_string).map_err(|_| {
                    ConnectError::invalid_argument(
                        "BuildNode structured_attrs_json is not valid UTF-8",
                    )
                })
            })
            .transpose()?;

        let mut env_map = BTreeMap::new();
        for ev in node.env {
            let key = str::from_utf8(
                ev.name
                    .as_deref()
                    .ok_or_else(|| ConnectError::invalid_argument("EnvVar is missing name"))?,
            )
            .map_err(|_| ConnectError::invalid_argument("EnvVar name is not valid UTF-8"))?
            .to_string();
            if structured_attrs.is_some() && key == STRUCTURED_ATTRS_ENV {
                return Err(ConnectError::invalid_argument(
                    "BuildNode sets both structured_attrs_json and __json in env",
                ));
            }
            let val = ev.value.map_or_else(Vec::new, |v| v.to_vec());
            if env_map.insert(key.clone(), val).is_some() {
                return Err(ConnectError::invalid_argument(format!(
                    "duplicate EnvVar '{key}' in '{path}'"
                )));
            }
        }

        let drv = Derivation {
            name,
            outputs: drv_outputs,
            input_srcs,
            input_drvs,
            platform,
            builder,
            args,
            env: env_map.into_iter().collect(),
            structured_attrs,
        };
        let aterm = drv.unparse().map_err(|e| {
            ConnectError::invalid_argument(format!("cannot encode ATerm for '{path}': {e}"))
        })?;
        let computed = drv.drv_path_for(&aterm).map_err(|e| {
            ConnectError::invalid_argument(format!("cannot hash ATerm for '{path}': {e}"))
        })?;
        if computed != path {
            return Err(ConnectError::invalid_argument(format!(
                "reconstructed derivation path '{computed}' does not match declared '{path}'"
            )));
        }

        let mut references = drv.input_srcs;
        references.extend(drv.input_drvs.into_keys());
        Ok(Node {
            path,
            outputs: static_outputs,
            build: Some(BuildSpec {
                aterm,
                references,
                input_pruned,
            }),
        })
    }

    fn resolve_targets(
        &self,
        targets: &[BuildTarget],
    ) -> Result<Vec<(u32, Vec<String>)>, ConnectError> {
        let mut out = Vec::with_capacity(targets.len());
        for t in targets {
            let h = t
                .handle
                .ok_or_else(|| ConnectError::invalid_argument("BuildTarget is missing handle"))?;
            if !self.nodes.contains_key(&h) {
                return Err(ConnectError::invalid_argument(format!(
                    "BuildTarget names unknown handle {h}"
                )));
            }
            let sorted: BTreeSet<&str> = t.outputs.iter().map(String::as_str).collect();
            out.push((h, sorted.into_iter().map(str::to_string).collect()));
        }
        Ok(out)
    }
}

type DecodedOutputs = (
    BTreeMap<String, DerivationOutput>,
    BTreeMap<String, Option<StorePath>>,
);

fn decode_outputs(drv_name: &str, raw: &[bp::Output]) -> Result<DecodedOutputs, ConnectError> {
    let mut drv_outs = BTreeMap::new();
    let mut static_outs = BTreeMap::new();
    for o in raw {
        let name = o
            .name
            .as_deref()
            .ok_or_else(|| ConnectError::invalid_argument("Output is missing name"))?
            .to_string();
        let (out, sp) = match &o.kind {
            Some(OutputKind::InputAddressed(ia)) => {
                let p = decode_store_path(ia.store_path.as_option())?;
                (DerivationOutput::InputAddressed(p.clone()), Some(p))
            }
            Some(OutputKind::Fixed(f)) => {
                let method = decode_method(f.method.and_then(|m| m.as_known()))?;
                let hash = decode_digest(f.digest.as_option())?;
                let out = DerivationOutput::Fixed { method, hash };
                let computed = out
                    .path(drv_name, &name)
                    .map_err(|e| ConnectError::invalid_argument(e.to_string()))?
                    .ok_or_else(|| {
                        ConnectError::invalid_argument(format!(
                            "fixed output '{name}' has no store path"
                        ))
                    })?;
                if f.store_path.is_set() {
                    let declared = decode_store_path(f.store_path.as_option())?;
                    if declared != computed {
                        return Err(ConnectError::invalid_argument(format!(
                            "fixed output '{name}' path '{declared}' does not match '{computed}'"
                        )));
                    }
                }
                (out, Some(computed))
            }
            Some(OutputKind::FloatingCa(ca)) => {
                let method = decode_method(ca.method.and_then(|m| m.as_known()))?;
                let algo = decode_hash_algo(ca.hash_algorithm.and_then(|a| a.as_known()))?;
                (DerivationOutput::CaFloating { method, algo }, None)
            }
            Some(OutputKind::Deferred(_)) => (DerivationOutput::Deferred, None),
            None => {
                return Err(ConnectError::invalid_argument(format!(
                    "Output '{name}' is missing kind"
                )));
            }
        };
        if drv_outs.insert(name.clone(), out).is_some() {
            return Err(ConnectError::invalid_argument(format!(
                "duplicate output '{name}'"
            )));
        }
        static_outs.insert(name, sp);
    }
    Ok((drv_outs, static_outs))
}

fn decode_selection(sel: &OutputSelection) -> Result<InputNode, ConnectError> {
    let outputs: BTreeSet<String> = sel.outputs.iter().cloned().collect();
    let mut children = BTreeMap::new();
    for dyn_sel in &sel.dynamic {
        let name = dyn_sel
            .output
            .as_deref()
            .ok_or_else(|| {
                ConnectError::invalid_argument("DynamicOutputSelection is missing output")
            })?
            .to_string();
        let inner = dyn_sel.selection.as_option().ok_or_else(|| {
            ConnectError::invalid_argument("DynamicOutputSelection is missing selection")
        })?;
        children.insert(name, decode_selection(inner)?);
    }
    Ok(InputNode { outputs, children })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping_matches_nix_table() {
        assert_eq!(map_success(0), Some(SuccessKind::SUCCESS_KIND_BUILT));
        assert_eq!(map_success(1), Some(SuccessKind::SUCCESS_KIND_FETCHED));
        assert_eq!(
            map_success(2),
            Some(SuccessKind::SUCCESS_KIND_ALREADY_PRESENT)
        );
        assert_eq!(
            map_success(13),
            Some(SuccessKind::SUCCESS_KIND_ALREADY_PRESENT)
        );
        assert_eq!(map_success(3), None);
        assert_eq!(map_failure(3, ""), FailureKind::FAILURE_KIND_PERMANENT);
        assert_eq!(
            map_failure(5, "hash mismatch in fixed-output derivation '/x'"),
            FailureKind::FAILURE_KIND_HASH_MISMATCH
        );
        assert_eq!(
            map_failure(5, "other"),
            FailureKind::FAILURE_KIND_OUTPUT_REJECTED
        );
        assert_eq!(map_failure(6, ""), FailureKind::FAILURE_KIND_TRANSIENT);
        assert_eq!(map_failure(8, ""), FailureKind::FAILURE_KIND_TIMED_OUT);
        assert_eq!(
            map_failure(10, ""),
            FailureKind::FAILURE_KIND_DEPENDENCY_FAILED
        );
        assert_eq!(
            map_failure(12, ""),
            FailureKind::FAILURE_KIND_NOT_DETERMINISTIC
        );
    }

    #[test]
    fn reconstructs_derivation_and_rejects_mismatch() {
        let out_path = StorePath::from_base_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo").unwrap();
        let drv = Derivation {
            name: "demo".into(),
            outputs: BTreeMap::from([(
                "out".into(),
                DerivationOutput::InputAddressed(out_path.clone()),
            )]),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            args: vec![b"-c".to_vec(), b"true".to_vec()],
            env: vec![("out".into(), out_path.to_string().into_bytes())],
            structured_attrs: Some(r#"{"a":1}"#.into()),
            ..Derivation::default()
        };
        let aterm = drv.unparse().unwrap();
        let drv_path = drv.drv_path_for(&aterm).unwrap();

        let make_node = |p: &StorePath| BuildNode {
            handle: Some(1),
            derivation_path: MessageField::some(encode_store_path(p).unwrap()),
            outputs: vec![bp::Output {
                name: Some("out".into()),
                kind: Some(OutputKind::InputAddressed(bp::InputAddressedOutput {
                    store_path: MessageField::some(encode_store_path(&out_path).unwrap()),
                })),
            }],
            platform: Some("x86_64-linux".into()),
            builder: Some(Bytes::from_static(b"/bin/sh")),
            args: vec![Bytes::from_static(b"-c"), Bytes::from_static(b"true")],
            env: vec![bp::EnvVar {
                name: Some(Bytes::from_static(b"out")),
                value: Some(Bytes::from(out_path.to_string().into_bytes())),
            }],
            structured_attrs_json: Some(Bytes::from_static(br#"{"a":1}"#)),
            ..BuildNode::default()
        };

        Graph::from_batches(vec![GraphBatch {
            builds: vec![make_node(&drv_path)],
            ..GraphBatch::default()
        }])
        .unwrap();

        let wrong = StorePath::from_base_name("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-demo.drv").unwrap();
        assert!(
            Graph::from_batches(vec![GraphBatch {
                builds: vec![make_node(&wrong)],
                ..GraphBatch::default()
            }])
            .is_err()
        );
    }

    #[test]
    fn parse_options_preserves_explicit_timeout() {
        let (unset, _, _) = parse_options(Some(&BuildOptions::default()));
        assert_eq!(unset.build_timeout, 0);
        assert!(unset.overrides.iter().all(|(k, _)| k != "timeout"));

        for (secs, want) in [(0, "0"), (15, "15")] {
            let (opts, _, _) = parse_options(Some(&BuildOptions {
                timeout_secs: Some(secs),
                ..BuildOptions::default()
            }));
            assert_eq!(opts.build_timeout, secs);
            assert_eq!(opts.overrides, [("timeout".to_string(), want.to_string())]);
        }
    }
}
