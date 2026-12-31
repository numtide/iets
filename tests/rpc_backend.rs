//! End-to-end tests of the ConnectRPC `StoreService` and `BuildService` backend.
#![cfg(not(target_os = "wasi"))]

use std::collections::HashMap;
use std::fs;
use std::future::{Future, pending};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::slice;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use buffa::MessageField;
use buffa::bytes::Bytes;
use connectrpc::server::{ConnectionInfo, Server};
use connectrpc::{
    ConnectError, Encodable, InboundStream, Limits, RequestContext, Response, Router,
    ServiceRequest, ServiceResult, ServiceStream,
};
use futures::StreamExt;
use http::header::AUTHORIZATION;
use iets::build::backend;
use iets::error::Error;
use iets::remote::rpc::build_proto::build_finished::Outcome as FinishedOutcome;
use iets::remote::rpc::build_proto::build_request::Message as BuildReqMsg;
use iets::remote::rpc::build_proto::build_response::Message as BuildRespMsg;
use iets::remote::rpc::build_proto::output::Kind as OutputKind;
use iets::remote::rpc::build_proto::plan_build_request::Message as PlanReqMsg;
use iets::remote::rpc::build_proto::{
    self as bp, BuildFailure, BuildFinished, BuildLog, BuildOptions, BuildPhase, BuildResponse,
    BuildService, BuildServiceExt, BuildStarted, BuildSuccess, FailureKind, GetBuilderInfoResponse,
    OutputPath, PlanBuildResponse, SuccessKind,
};
use iets::remote::rpc::store_proto::ensure_objects_response::Message as EnsureRespMsg;
use iets::remote::rpc::store_proto::ensure_result::Outcome as EnsureOutcome;
use iets::remote::rpc::store_proto::get_objects_response::Message as GetRespMsg;
use iets::remote::rpc::store_proto::object_header::Delivery;
use iets::remote::rpc::store_proto::put_objects_request::Message as PutReqMsg;
use iets::remote::rpc::store_proto::tree_entry::Entry as TreeEntryKind;
use iets::remote::rpc::store_proto::{
    self as sp, AddRootResponse, BatchGetObjectInfoResponse, EnsureObjectsResponse, EnsureReady,
    EnsureResult, GetClosureResponse, GetObjectsResponse, GetStoreInfoResponse, ObjectHeader,
    ObjectInfo, ObjectMissing, PutObjectsResponse, Signature, StoreService, StoreServiceExt,
};
use iets::remote::worker::{Options, Transport};
use iets::store::hash::{nix32_decode_fixed, nix32_encode};
use iets::store::path::{StorePath, store_dir};
use iets_e2e::hermetic::{bin, ok, stderr, stdout};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::runtime::Builder as RuntimeBuilder;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

#[derive(Clone)]
enum StoredPayload {
    Inline(Bytes),
    Local(PathBuf),
    Entries(Vec<sp::TreeEntry>),
}

#[derive(Clone)]
struct StoredObj {
    info: ObjectInfo,
    payload: StoredPayload,
}

#[derive(Clone)]
struct UploadedObj {
    header: ObjectHeader,
    entries: Vec<sp::TreeEntry>,
}

struct StoreState {
    writable: bool,
    accepts_local_paths: bool,
    serves_local_paths: bool,
    supports_ensure: bool,
    supports_roots: bool,
    force_local_hint_on_get: bool,
    fail_ensure: bool,
    objects: HashMap<[u8; 20], StoredObj>,
    uploaded: Vec<UploadedObj>,
    roots: Vec<(String, Bytes)>,
    queried_digests: Vec<[u8; 20]>,
    auth_headers: Vec<Option<String>>,
    put_encodings: Vec<Option<String>>,
}

impl Default for StoreState {
    fn default() -> Self {
        Self {
            writable: true,
            accepts_local_paths: false,
            serves_local_paths: false,
            supports_ensure: true,
            supports_roots: false,
            force_local_hint_on_get: false,
            fail_ensure: false,
            objects: HashMap::new(),
            uploaded: Vec::new(),
            roots: Vec::new(),
            queried_digests: Vec::new(),
            auth_headers: Vec::new(),
            put_encodings: Vec::new(),
        }
    }
}

struct RecordedBuild {
    options: Option<BuildOptions>,
    sources: Vec<String>,
    builds: Vec<bp::BuildNode>,
    pruned: Vec<bp::PrunedNode>,
    targets: Vec<bp::BuildTarget>,
}

#[derive(Default)]
struct BuildState {
    supports_plan: bool,
    requires_input_derivations: bool,
    fail_with: Option<(FailureKind, String)>,
    builds: Vec<RecordedBuild>,
    plans: usize,
}

struct MockStore(Arc<Mutex<StoreState>>);
struct MockBuilder(Arc<Mutex<BuildState>>);

fn digest20(b: &[u8]) -> [u8; 20] {
    b.try_into().expect("20-byte digest")
}

fn sp_proto(path: &StorePath) -> sp::StorePath {
    let d = nix32_decode_fixed::<20>(path.hash_part()).unwrap();
    sp::StorePath {
        digest: Some(Bytes::copy_from_slice(&d)),
        name: Some(path.name().to_string()),
    }
}

fn sp_base(p: &sp::StorePath) -> String {
    format!(
        "{}-{}",
        nix32_encode(p.digest.as_deref().unwrap()),
        p.name.as_deref().unwrap()
    )
}

fn header_str(ctx: &RequestContext, name: &str) -> Option<String> {
    ctx.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

impl StoreService for MockStore {
    async fn get_store_info<'a>(
        &'a self,
        ctx: RequestContext,
        _request: ServiceRequest<'_, sp::GetStoreInfoRequest>,
    ) -> ServiceResult<impl Encodable<GetStoreInfoResponse> + Send + use<'a>> {
        let mut st = self.0.lock().unwrap();
        st.auth_headers.push(
            ctx.headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        );
        Ok(Response::new(GetStoreInfoResponse {
            store_dir: Some(store_dir().to_string()),
            writable: Some(st.writable),
            accepts_local_paths: Some(st.accepts_local_paths),
            serves_local_paths: Some(st.serves_local_paths),
            supports_ensure: Some(st.supports_ensure),
            accepts_unsigned: Some(true),
            supports_roots: Some(st.supports_roots),
            max_frame_bytes: None,
            max_batch_digests: None,
            accepts_local_path_filter: Some(st.accepts_local_paths),
        }))
    }

    async fn batch_get_object_info<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::BatchGetObjectInfoRequest>,
    ) -> ServiceResult<impl Encodable<BatchGetObjectInfoResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let include_meta = req.include_metadata.unwrap_or(false);
        let mut st = self.0.lock().unwrap();
        let mut out = Vec::new();
        for d in &req.digests {
            let key = digest20(d);
            st.queried_digests.push(key);
            if let Some(obj) = st.objects.get(&key) {
                if include_meta {
                    out.push(obj.info.clone());
                } else {
                    out.push(ObjectInfo {
                        store_path: obj.info.store_path.clone(),
                        ..ObjectInfo::default()
                    });
                }
            }
        }
        Ok(Response::new(BatchGetObjectInfoResponse {
            objects: out,
            errors: Vec::new(),
        }))
    }

    async fn get_closure(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::GetClosureRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<GetClosureResponse> + Send + use<>>> {
        let req = request.to_owned_message();
        let include_meta = req.include_metadata.unwrap_or(false);
        let mut out = Vec::new();
        {
            let st = self.0.lock().unwrap();
            let mut seen = HashMap::new();
            let mut stack: Vec<[u8; 20]> = req.digests.iter().map(|d| digest20(d)).collect();
            while let Some(key) = stack.pop() {
                if seen.insert(key, ()).is_some() {
                    continue;
                }
                if let Some(obj) = st.objects.get(&key) {
                    for r in &obj.info.references {
                        stack.push(digest20(r.digest.as_deref().unwrap()));
                    }
                    out.push(if include_meta {
                        obj.info.clone()
                    } else {
                        ObjectInfo {
                            store_path: obj.info.store_path.clone(),
                            ..ObjectInfo::default()
                        }
                    });
                }
            }
        }
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            for obj in out {
                let _ = tx.send(Ok(GetClosureResponse { objects: vec![obj] })).await;
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn get_objects(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::GetObjectsRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<GetObjectsResponse> + Send + use<>>> {
        let req = request.to_owned_message();
        let allow_local = req.allow_local_paths.unwrap_or(false);
        let (tx, rx) = mpsc::channel(16);
        let state = Arc::clone(&self.0);
        tokio::spawn(async move {
            let mut handle = 1u32;
            for d in req.digests {
                let key = digest20(&d);
                let (found, force_local) = {
                    let st = state.lock().unwrap();
                    (st.objects.get(&key).cloned(), st.force_local_hint_on_get)
                };
                let Some(obj) = found else {
                    let _ = tx
                        .send(Ok(GetObjectsResponse {
                            message: Some(GetRespMsg::Missing(Box::new(ObjectMissing {
                                digest: Some(d),
                            }))),
                        }))
                        .await;
                    continue;
                };
                let h = handle;
                handle += 1;
                match obj.payload {
                    StoredPayload::Inline(data) => {
                        let _ = tx
                            .send(Ok(GetObjectsResponse {
                                message: Some(GetRespMsg::Header(Box::new(ObjectHeader {
                                    handle: Some(h),
                                    info: MessageField::some(obj.info),
                                    delivery: Some(Delivery::InlineContent(sp::InlineContent {
                                        content: Some(data),
                                    })),
                                }))),
                            }))
                            .await;
                    }
                    StoredPayload::Local(path) if allow_local || force_local => {
                        let _ = tx
                            .send(Ok(GetObjectsResponse {
                                message: Some(GetRespMsg::Header(Box::new(ObjectHeader {
                                    handle: Some(h),
                                    info: MessageField::some(obj.info),
                                    delivery: Some(Delivery::LocalHint(sp::LocalPath {
                                        path: Some(Bytes::from(
                                            path.to_string_lossy().into_owned().into_bytes(),
                                        )),
                                        filter: MessageField::none(),
                                    })),
                                }))),
                            }))
                            .await;
                    }
                    StoredPayload::Local(path) => {
                        let data = fs::read(path).unwrap();
                        let _ = tx
                            .send(Ok(GetObjectsResponse {
                                message: Some(GetRespMsg::Header(Box::new(ObjectHeader {
                                    handle: Some(h),
                                    info: MessageField::some(obj.info),
                                    delivery: Some(Delivery::InlineContent(sp::InlineContent {
                                        content: Some(Bytes::from(data)),
                                    })),
                                }))),
                            }))
                            .await;
                    }
                    StoredPayload::Entries(entries) => {
                        let _ = tx
                            .send(Ok(GetObjectsResponse {
                                message: Some(GetRespMsg::Header(Box::new(ObjectHeader {
                                    handle: Some(h),
                                    info: MessageField::some(obj.info),
                                    delivery: Some(Delivery::Streamed(
                                        sp::StreamedContent::default(),
                                    )),
                                }))),
                            }))
                            .await;
                        let _ = tx
                            .send(Ok(GetObjectsResponse {
                                message: Some(GetRespMsg::Data(Box::new(sp::TreeData {
                                    handle: Some(h),
                                    entries,
                                }))),
                            }))
                            .await;
                    }
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn put_objects<'a>(
        &'a self,
        ctx: RequestContext,
        mut requests: InboundStream<sp::PutObjectsRequest>,
    ) -> ServiceResult<impl Encodable<PutObjectsResponse> + Send + use<'a>> {
        {
            let mut st = self.0.lock().unwrap();
            if !st.writable {
                return Err(ConnectError::permission_denied("read-only store"));
            }
            st.put_encodings
                .push(header_str(&ctx, "connect-content-encoding"));
        }
        let mut cur: Option<UploadedObj> = None;
        let mut done = Vec::new();
        while let Some(item) = requests.next().await {
            let req = item?.to_owned_message();
            match req.message {
                Some(PutReqMsg::Header(hdr)) => {
                    assert!(cur.is_none(), "overlapping streamed object");
                    let streamed = matches!(hdr.delivery, Some(Delivery::Streamed(_)));
                    let rec = UploadedObj {
                        header: *hdr,
                        entries: Vec::new(),
                    };
                    if streamed {
                        cur = Some(rec);
                    } else {
                        done.push(rec);
                    }
                }
                Some(PutReqMsg::Data(data)) => {
                    let rec = cur.as_mut().expect("active streamed object");
                    assert_eq!(data.handle, rec.header.handle);
                    let mut ended = false;
                    let mut aborted = false;
                    for e in data.entries {
                        match &e.entry {
                            Some(TreeEntryKind::End(_)) => ended = true,
                            Some(TreeEntryKind::Abort(_)) => aborted = true,
                            _ => {}
                        }
                        rec.entries.push(e);
                    }
                    if aborted {
                        cur = None;
                    } else if ended {
                        done.push(cur.take().unwrap());
                    }
                }
                Some(PutReqMsg::Heartbeat(_)) | None => {}
            }
        }
        let accepted = done.len() as u64;
        let mut st = self.0.lock().unwrap();
        for u in done {
            let info = u.header.info.as_option().unwrap().clone();
            let key = digest20(
                info.store_path
                    .as_option()
                    .unwrap()
                    .digest
                    .as_deref()
                    .unwrap(),
            );
            let payload = match &u.header.delivery {
                Some(Delivery::InlineContent(c)) => {
                    StoredPayload::Inline(c.content.clone().unwrap_or_default())
                }
                Some(Delivery::LocalHint(l)) => StoredPayload::Local(PathBuf::from(
                    String::from_utf8(l.path.as_deref().unwrap().to_vec()).unwrap(),
                )),
                _ => StoredPayload::Entries(u.entries.clone()),
            };
            st.objects.insert(key, StoredObj { info, payload });
            st.uploaded.push(u);
        }
        Ok(Response::new(PutObjectsResponse {
            accepted_count: Some(accepted),
            bytes_stored: Some(0),
        }))
    }

    async fn ensure_objects(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::EnsureObjectsRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<EnsureObjectsResponse> + Send + use<>>> {
        let req = request.to_owned_message();
        let fail = self.0.lock().unwrap().fail_ensure;
        let (tx, rx) = mpsc::channel(16);
        let state = Arc::clone(&self.0);
        tokio::spawn(async move {
            for p in req.store_paths {
                let d = p.digest.clone().unwrap();
                let outcome = if fail {
                    EnsureOutcome::Error("not in cache".into())
                } else {
                    let key = digest20(&d);
                    state.lock().unwrap().objects.insert(
                        key,
                        StoredObj {
                            info: ObjectInfo {
                                store_path: MessageField::some(p),
                                ..ObjectInfo::default()
                            },
                            payload: StoredPayload::Inline(Bytes::from_static(b"sub")),
                        },
                    );
                    EnsureOutcome::Ready(EnsureReady::default())
                };
                let _ = tx
                    .send(Ok(EnsureObjectsResponse {
                        message: Some(EnsureRespMsg::Result(Box::new(EnsureResult {
                            digest: Some(d),
                            outcome: Some(outcome),
                        }))),
                    }))
                    .await;
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn add_root<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::AddRootRequest>,
    ) -> ServiceResult<impl Encodable<AddRootResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let mut st = self.0.lock().unwrap();
        if !st.supports_roots {
            return Err(ConnectError::unimplemented("roots not supported"));
        }
        let sp = req.store_path.into_option().unwrap();
        let name = format!(
            "{}-{}",
            nix32_encode(sp.digest.as_deref().unwrap()),
            sp.name.unwrap()
        );
        st.roots.push((name, req.link_path.unwrap()));
        Ok(Response::new(AddRootResponse::default()))
    }
}

fn static_realised(outputs: &[bp::Output]) -> Vec<OutputPath> {
    outputs
        .iter()
        .filter_map(|o| {
            let sp = match &o.kind {
                Some(OutputKind::InputAddressed(ia)) => ia.store_path.as_option()?.clone(),
                Some(OutputKind::Fixed(f)) => f.store_path.as_option()?.clone(),
                _ => return None,
            };
            Some(OutputPath {
                name: o.name.clone(),
                store_path: MessageField::some(sp),
            })
        })
        .collect()
}

impl BuildService for MockBuilder {
    async fn get_builder_info<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, bp::GetBuilderInfoRequest>,
    ) -> ServiceResult<impl Encodable<GetBuilderInfoResponse> + Send + use<'a>> {
        let st = self.0.lock().unwrap();
        Ok(Response::new(GetBuilderInfoResponse {
            store_dir: Some(store_dir().to_string()),
            platforms: Vec::new(),
            features: Vec::new(),
            supports_plan: Some(st.supports_plan),
            max_frame_bytes: None,
            requires_input_derivations: Some(st.requires_input_derivations),
        }))
    }

    async fn build(
        &self,
        _ctx: RequestContext,
        mut requests: InboundStream<bp::BuildRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<BuildResponse> + Send + use<>>> {
        let state = Arc::clone(&self.0);
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(async move {
            let mut rec = RecordedBuild {
                options: None,
                sources: Vec::new(),
                builds: Vec::new(),
                pruned: Vec::new(),
                targets: Vec::new(),
            };
            let mut outputs_by_handle: HashMap<u32, (Vec<OutputPath>, bool)> = HashMap::new();
            while let Some(item) = requests.next().await {
                let req = item.unwrap().to_owned_message();
                match req.message {
                    Some(BuildReqMsg::Header(h)) => {
                        rec.options = h.options.into_option();
                    }
                    Some(BuildReqMsg::Graph(g)) => {
                        for s in g.sources {
                            rec.sources.push(sp_base(s.store_path.as_option().unwrap()));
                        }
                        for p in g.pruned {
                            outputs_by_handle
                                .insert(p.handle.unwrap(), (static_realised(&p.outputs), true));
                            rec.pruned.push(p);
                        }
                        for b in g.builds {
                            outputs_by_handle
                                .insert(b.handle.unwrap(), (static_realised(&b.outputs), false));
                            rec.builds.push(b);
                        }
                    }
                    Some(BuildReqMsg::Start(s)) => {
                        rec.targets.extend(s.targets);
                    }
                    _ => {}
                }
            }
            let targets = rec.targets.clone();
            let fail_with = {
                let mut st = state.lock().unwrap();
                let f = st.fail_with.clone();
                st.builds.push(rec);
                f
            };
            let _ = tx
                .send(Ok(BuildResponse {
                    message: Some(BuildRespMsg::Heartbeat(bp::Heartbeat::default())),
                }))
                .await;
            for t in targets {
                let h = t.handle.unwrap();
                let (outs, was_pruned) = outputs_by_handle.get(&h).cloned().unwrap();
                let _ = tx
                    .send(Ok(BuildResponse {
                        message: Some(BuildRespMsg::Started(BuildStarted { handle: Some(h) })),
                    }))
                    .await;
                let _ = tx
                    .send(Ok(BuildResponse {
                        message: Some(BuildRespMsg::Phase(BuildPhase {
                            handle: Some(h),
                            phase: Some("buildPhase".into()),
                        })),
                    }))
                    .await;
                let _ = tx
                    .send(Ok(BuildResponse {
                        message: Some(BuildRespMsg::Log(BuildLog {
                            handle: Some(h),
                            data: Some(Bytes::from_static(b"line one\nline two\n")),
                        })),
                    }))
                    .await;
                let outcome = match &fail_with {
                    Some((kind, msg)) => FinishedOutcome::Failure(BuildFailure {
                        kind: Some((*kind).into()),
                        message: Some(msg.clone()),
                    }),
                    None => FinishedOutcome::Success(BuildSuccess {
                        kind: Some(
                            if was_pruned {
                                SuccessKind::SUCCESS_KIND_ALREADY_PRESENT
                            } else {
                                SuccessKind::SUCCESS_KIND_BUILT
                            }
                            .into(),
                        ),
                        outputs: outs,
                    }),
                };
                let _ = tx
                    .send(Ok(BuildResponse {
                        message: Some(BuildRespMsg::Finished(BuildFinished {
                            handle: Some(h),
                            outcome: Some(outcome),
                        })),
                    }))
                    .await;
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn plan_build<'a>(
        &'a self,
        _ctx: RequestContext,
        mut requests: InboundStream<bp::PlanBuildRequest>,
    ) -> ServiceResult<impl Encodable<PlanBuildResponse> + Send + use<'a>> {
        let mut will_build = Vec::new();
        while let Some(item) = requests.next().await {
            let req = item?.to_owned_message();
            if let Some(PlanReqMsg::Graph(g)) = req.message {
                for b in g.builds {
                    will_build.push(b.derivation_path.into_option().unwrap());
                }
            }
        }
        self.0.lock().unwrap().plans += 1;
        Ok(Response::new(PlanBuildResponse {
            will_build,
            will_fetch: Vec::new(),
            unknown: Vec::new(),
            download_bytes: Some(0),
            unpacked_bytes: Some(128),
        }))
    }
}

struct RunningServer {
    url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
    }
}

impl RunningServer {
    fn spawn<F, Fut>(router: Router, serve: F) -> Self
    where
        F: FnOnce(Server, std_mpsc::Sender<String>, oneshot::Receiver<()>) -> Fut + Send + 'static,
        Fut: Future<Output = ()>,
    {
        let (url_tx, url_rx) = std_mpsc::channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let thread = thread::spawn(move || {
            let rt = RuntimeBuilder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let limits = Limits::default()
                .with_max_message_size(16 * 1024 * 1024)
                .with_max_request_body_size(16 * 1024 * 1024);
            let server = Server::new(router).with_limits(limits);
            rt.block_on(serve(server, url_tx, stop_rx));
        });
        let url = url_rx.recv().unwrap();
        Self {
            url,
            shutdown: Some(stop_tx),
            thread: Some(thread),
        }
    }

    fn http(router: Router) -> Self {
        Self::spawn(router, |server, url_tx, mut stop_rx| async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            url_tx.send(format!("connect+http://{addr}")).unwrap();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = listener.accept() => {
                        let Ok((io, _)) = res else { break; };
                        tokio::spawn(server.serve_connection(io, ConnectionInfo::new(), pending()));
                    }
                }
            }
        })
    }

    #[cfg(unix)]
    fn unix(router: Router, sock: PathBuf) -> Self {
        Self::spawn(router, move |server, url_tx, mut stop_rx| async move {
            let listener = UnixListener::bind(&sock).unwrap();
            url_tx
                .send(format!("connect+unix://{}", sock.display()))
                .unwrap();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = listener.accept() => {
                        let Ok((io, _)) = res else { break; };
                        tokio::spawn(server.serve_connection(io, ConnectionInfo::new(), pending()));
                    }
                }
            }
        })
    }
}

fn combined_router(store: Arc<Mutex<StoreState>>, builder: Arc<Mutex<BuildState>>) -> Router {
    let r = Arc::new(MockStore(store)).register(Router::new());
    Arc::new(MockBuilder(builder)).register(r)
}

#[test]
fn build_single_endpoint_uploads_typed_sources_and_no_drvs() {
    let store = Arc::new(Mutex::new(StoreState::default()));
    let builder = Arc::new(Mutex::new(BuildState::default()));
    let server = RunningServer::http(combined_router(Arc::clone(&store), Arc::clone(&builder)));

    let env = bin();
    let work = tempfile::tempdir().unwrap();
    let src_dir = work.path().join("src");
    fs::create_dir(&src_dir).unwrap();
    let script = src_dir.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
    #[cfg(unix)]
    {
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("run.sh", src_dir.join("alias")).unwrap();
    }
    let expr = work.path().join("default.nix");
    fs::write(
        &expr,
        r#"
let
  note = builtins.toFile "note.txt" "hello";
  dep = derivation {
    name = "dep";
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "echo ${note} > $out" ];
  };
in derivation {
  name = "app";
  system = "x86_64-linux";
  builder = "/bin/sh";
  src = ./src;
  args = [ "-c" "echo ${dep} > $out" ];
}
"#,
    )
    .unwrap();

    let out = stdout(&ok(env.cmd().args([
        "build",
        "--builder",
        &server.url,
        "--cores",
        "3",
        expr.to_str().unwrap(),
    ])));
    assert!(out.trim().ends_with("-app"), "unexpected stdout: {out}");

    let st = store.lock().unwrap();
    assert_eq!(
        st.uploaded.len(),
        2,
        "only the 2 sources should be uploaded"
    );
    let mut saw_inline = false;
    let mut saw_streamed = false;
    for u in &st.uploaded {
        let name = u
            .header
            .info
            .as_option()
            .unwrap()
            .store_path
            .as_option()
            .unwrap()
            .name
            .as_deref()
            .unwrap();
        assert!(!name.ends_with(".drv"), "unexpected .drv upload: {name}");
        match &u.header.delivery {
            Some(Delivery::InlineContent(c)) if name == "note.txt" => {
                assert_eq!(c.content.as_deref(), Some(&b"hello"[..]));
                saw_inline = true;
            }
            Some(Delivery::Streamed(_)) if name == "src" => {
                #[cfg(unix)]
                {
                    assert!(u.entries.iter().any(|e| matches!(
                        &e.entry,
                        Some(TreeEntryKind::File(f))
                            if f.path.as_deref() == Some(b"run.sh") && f.executable == Some(true)
                    )));
                    assert!(u.entries.iter().any(|e| matches!(
                        &e.entry,
                        Some(TreeEntryKind::Symlink(s))
                            if s.path.as_deref() == Some(b"alias")
                                && s.target.as_deref() == Some(b"run.sh")
                    )));
                }
                saw_streamed = true;
            }
            other => panic!("unexpected upload {name}: {other:?}"),
        }
    }
    assert!(saw_inline && saw_streamed);

    let bs = builder.lock().unwrap();
    assert_eq!(bs.builds.len(), 1);
    let rec = &bs.builds[0];
    assert_eq!(rec.options.as_ref().unwrap().cores, Some(3));
    assert_eq!(rec.builds.len(), 2);
    assert!(rec.pruned.is_empty());
    let names: Vec<&str> = rec
        .builds
        .iter()
        .map(|b| {
            b.derivation_path
                .as_option()
                .unwrap()
                .name
                .as_deref()
                .unwrap()
        })
        .collect();
    assert_eq!(names, vec!["dep.drv", "app.drv"]);
    // Confirm no .drv digest was ever queried on StoreService.
    for b in &rec.builds {
        let d = digest20(
            b.derivation_path
                .as_option()
                .unwrap()
                .digest
                .as_deref()
                .unwrap(),
        );
        assert!(!st.queried_digests.contains(&d));
        assert_eq!(
            b.hash_derivation_modulo.as_deref().map(<[u8]>::len),
            Some(32),
            "expected cached hash_derivation_modulo on BuildNode"
        );
    }
}

#[test]
fn build_split_store_and_builder_prunes_valid_dependency() {
    let store = Arc::new(Mutex::new(StoreState::default()));
    let builder = Arc::new(Mutex::new(BuildState::default()));
    let store_srv =
        RunningServer::http(Arc::new(MockStore(Arc::clone(&store))).register(Router::new()));
    let build_srv =
        RunningServer::http(Arc::new(MockBuilder(Arc::clone(&builder))).register(Router::new()));
    let url = format!("{}?store={}", build_srv.url, store_srv.url);

    let env = bin();
    let work = tempfile::tempdir().unwrap();
    let expr = work.path().join("default.nix");
    fs::write(
        &expr,
        r#"
let
  leaf = builtins.toFile "leaf.txt" "only-for-dep";
  dep = derivation {
    name = "dep";
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "echo ${leaf} > $out" ];
  };
in derivation {
  name = "top";
  system = "x86_64-linux";
  builder = "/bin/sh";
  args = [ "-c" "echo ${dep} > $out" ];
}
"#,
    )
    .unwrap();

    // First build computes dep's output path and records both nodes.
    let _ = ok(env
        .cmd()
        .args(["build", "--builder", &url, expr.to_str().unwrap()]));
    let dep_out = {
        let bs = builder.lock().unwrap();
        let dep = &bs.builds[0].builds[0];
        static_realised(&dep.outputs)[0]
            .store_path
            .as_option()
            .unwrap()
            .clone()
    };
    // Seed only dep's output (dropping leaf.txt) so the second build proves
    // leaf.txt is neither queried nor re-uploaded beneath a pruned dependency.
    let leaf_digest = {
        let mut st = store.lock().unwrap();
        assert_eq!(st.uploaded.len(), 1);
        let leaf_d = digest20(
            st.uploaded[0]
                .header
                .info
                .as_option()
                .unwrap()
                .store_path
                .as_option()
                .unwrap()
                .digest
                .as_deref()
                .unwrap(),
        );
        st.objects.clear();
        st.uploaded.clear();
        st.queried_digests.clear();
        let key = digest20(dep_out.digest.as_deref().unwrap());
        st.objects.insert(
            key,
            StoredObj {
                info: ObjectInfo {
                    store_path: MessageField::some(dep_out),
                    ..ObjectInfo::default()
                },
                payload: StoredPayload::Inline(Bytes::from_static(b"cached")),
            },
        );
        leaf_d
    };

    let out = stdout(&ok(env.cmd().args([
        "build",
        "--builder",
        &url,
        expr.to_str().unwrap(),
    ])));
    assert!(out.trim().ends_with("-top"));
    {
        let st = store.lock().unwrap();
        assert!(
            st.uploaded.is_empty(),
            "source under pruned dep must not be uploaded"
        );
        assert!(
            !st.queried_digests.contains(&leaf_digest),
            "source under pruned dep must not be queried"
        );
    }

    let bs = builder.lock().unwrap();
    let second = &bs.builds[1];
    assert_eq!(second.pruned.len(), 1);
    assert_eq!(
        second.pruned[0]
            .derivation_path
            .as_option()
            .unwrap()
            .name
            .as_deref(),
        Some("dep.drv")
    );
    assert_eq!(second.builds.len(), 1);
    assert_eq!(
        second.builds[0]
            .derivation_path
            .as_option()
            .unwrap()
            .name
            .as_deref(),
        Some("top.drv")
    );
    assert!(
        second.sources.is_empty(),
        "pruned dep's leaf source should not be emitted: {:?}",
        second.sources
    );
}

#[cfg(unix)]
#[test]
fn unix_socket_uses_local_hint_and_bearer_token() {
    let store = Arc::new(Mutex::new(StoreState {
        accepts_local_paths: true,
        serves_local_paths: true,
        supports_roots: true,
        ..StoreState::default()
    }));
    let builder = Arc::new(Mutex::new(BuildState::default()));
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("s.sock");
    let tok = tmp.path().join("token");
    fs::write(&tok, "secret-tok\n").unwrap();
    let server = RunningServer::unix(
        combined_router(Arc::clone(&store), Arc::clone(&builder)),
        sock,
    );
    let url = format!("{}?token-file={}", server.url, tok.display());

    let env = bin();
    let work = tempfile::tempdir().unwrap();
    let tree = work.path().join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("keep.txt"), "yes").unwrap();
    fs::write(tree.join("skip.txt"), "no").unwrap();
    let expr = work.path().join("default.nix");
    fs::write(
        &expr,
        r#"
let
  src = builtins.filterSource (p: _: baseNameOf p != "skip.txt") ./tree;
in derivation {
  name = "unix-app";
  system = "x86_64-linux";
  builder = "/bin/sh";
  inherit src;
}
"#,
    )
    .unwrap();

    let _ = ok(env
        .cmd()
        .args(["build", "--builder", &url, expr.to_str().unwrap()]));
    {
        let st = store.lock().unwrap();
        assert_eq!(st.auth_headers[0].as_deref(), Some("Bearer secret-tok"));
        assert_eq!(st.put_encodings[0], None, "unix socket skips zstd");
        assert_eq!(st.uploaded.len(), 1);
        match &st.uploaded[0].header.delivery {
            Some(Delivery::LocalHint(hint)) => {
                let paths = &hint.filter.as_option().expect("filtered hint").paths;
                assert_eq!(paths, &[Bytes::from_static(b"keep.txt")]);
            }
            other => panic!("expected LocalHint, got {other:?}"),
        }
    }

    // Seed an object with a local file and a reference, then fetch and query references.
    let local_file = tmp.path().join("obj-data");
    fs::write(&local_file, b"from-local-hint").unwrap();
    let sp = StorePath::from_base_name("00000000000000000000000000000000-out").unwrap();
    let dep = StorePath::from_base_name("11111111111111111111111111111111-dep").unwrap();
    {
        let mut st = store.lock().unwrap();
        let key = nix32_decode_fixed::<20>(sp.hash_part()).unwrap();
        st.objects.insert(
            key,
            StoredObj {
                info: ObjectInfo {
                    store_path: MessageField::some(sp_proto(&sp)),
                    references: vec![sp_proto(&dep)],
                    signatures: vec![Signature {
                        key_name: Some("cache.example-1".into()),
                        signature: Some(Bytes::from_static(&[7u8; 64])),
                    }],
                    ..ObjectInfo::default()
                },
                payload: StoredPayload::Local(local_file),
            },
        );
    }
    let transport = Transport::parse(&url).unwrap();
    let mut b = backend::open(&transport, &Options::default(), &mut |_| {}).unwrap();
    let dest_dir = tmp.path().join("fetched");
    fs::create_dir(&dest_dir).unwrap();
    b.fetch(&sp.to_string(), &dest_dir).unwrap();
    assert_eq!(
        fs::read(dest_dir.join(sp.base_name())).unwrap(),
        b"from-local-hint"
    );
    let refs = b.references(&sp.to_string()).unwrap();
    assert_eq!(refs.into_iter().collect::<Vec<_>>(), vec![dep]);

    // Daemonless GC root registration via StoreService.AddRoot on connect+unix://.
    let link = tmp.path().join("result");
    b.out_links(&[(sp.to_string(), Some(link.clone()))])
        .unwrap();
    assert_eq!(
        fs::read_link(&link).unwrap().to_str().unwrap(),
        sp.to_string()
    );
    let roots = store.lock().unwrap().roots.clone();
    assert_eq!(
        roots,
        vec![(
            sp.base_name().to_string(),
            Bytes::copy_from_slice(link.as_os_str().as_encoded_bytes()),
        )]
    );
}

#[test]
fn dry_run_and_failure_exit_codes_and_eval_store_rejection() {
    let store = Arc::new(Mutex::new(StoreState::default()));
    let builder = Arc::new(Mutex::new(BuildState {
        supports_plan: true,
        ..BuildState::default()
    }));
    let server = RunningServer::http(combined_router(Arc::clone(&store), Arc::clone(&builder)));

    let env = bin();
    let expr = r#"derivation { name = "x"; system = "x86_64-linux"; builder = "/bin/sh"; }"#;
    let plan_out = stdout(&ok(env.cmd().args([
        "build",
        "--builder",
        &server.url,
        "--dry-run",
        "--json",
        "-E",
        expr,
    ])));
    assert!(plan_out.contains("-x.drv"), "unexpected plan: {plan_out}");
    assert_eq!(builder.lock().unwrap().plans, 1);

    for (kind, want_exit) in [
        (FailureKind::FAILURE_KIND_PERMANENT, 100),
        (FailureKind::FAILURE_KIND_TIMED_OUT, 101),
        (FailureKind::FAILURE_KIND_INTERNAL, 1),
        (FailureKind::FAILURE_KIND_OOM_KILLED, 100),
        (FailureKind::FAILURE_KIND_INPUT_MISSING, 1),
    ] {
        builder.lock().unwrap().fail_with = Some((kind, "boom".into()));
        let res = env
            .cmd()
            .args(["build", "--builder", &server.url, "-E", expr])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&res.stderr);
        assert_eq!(
            res.status.code(),
            Some(want_exit),
            "kind={kind:?} stderr={err}"
        );
        assert_eq!(
            err.matches("x failed after").count(),
            1,
            "kind={kind:?} stderr={err}"
        );
        assert!(!err.contains("2 failed"), "kind={kind:?} stderr={err}");
    }

    let err = stderr(
        &bin()
            .cmd()
            .args(["eval-jobs", "--eval-store", &server.url, "-E", "{}"])
            .output()
            .unwrap(),
    );
    assert!(err.contains("--submit"), "unexpected stderr: {err}");
}

/// The fifth level is where the graph is expanded in one go, and a dry run has
/// no inputs of a derivation whose outputs are present.
#[test]
fn dry_run_prunes_a_deep_dependency() {
    let store = Arc::new(Mutex::new(StoreState::default()));
    let builder = Arc::new(Mutex::new(BuildState {
        supports_plan: true,
        ..BuildState::default()
    }));
    let server = RunningServer::http(combined_router(Arc::clone(&store), Arc::clone(&builder)));

    let env = bin();
    let expr = r#"
let
  mk = name: dep: derivation {
    inherit name dep;
    system = "x86_64-linux";
    builder = "/bin/sh";
  };
in mk "d0" (mk "d1" (mk "d2" (mk "d3" (mk "d4" (mk "d5" "none")))))
"#;

    // The build records d4's output path, the only object the dry run finds.
    let _ = ok(env
        .cmd()
        .args(["build", "--builder", &server.url, "-E", expr]));
    let d4_out = {
        let bs = builder.lock().unwrap();
        let d4 = bs.builds[0]
            .builds
            .iter()
            .find(|b| b.derivation_path.as_option().unwrap().name.as_deref() == Some("d4.drv"))
            .unwrap();
        static_realised(&d4.outputs)[0]
            .store_path
            .as_option()
            .unwrap()
            .clone()
    };
    {
        let mut st = store.lock().unwrap();
        st.objects.clear();
        st.objects.insert(
            digest20(d4_out.digest.as_deref().unwrap()),
            StoredObj {
                info: ObjectInfo {
                    store_path: MessageField::some(d4_out),
                    ..ObjectInfo::default()
                },
                payload: StoredPayload::Inline(Bytes::from_static(b"cached")),
            },
        );
    }

    let plan = stdout(&ok(env.cmd().args([
        "build",
        "--builder",
        &server.url,
        "--dry-run",
        "--json",
        "-E",
        expr,
    ])));
    assert!(plan.contains("-d3.drv"), "unexpected plan: {plan}");
    assert!(!plan.contains("-d4.drv"), "unexpected plan: {plan}");
}

#[test]
fn requires_input_derivations_controls_pruning() {
    let store = Arc::new(Mutex::new(StoreState::default()));
    let builder = Arc::new(Mutex::new(BuildState::default()));
    let server = RunningServer::http(combined_router(Arc::clone(&store), Arc::clone(&builder)));

    let env = bin();
    let mk_expr = |body: &str| {
        format!(
            r#"
let
  depSrc = builtins.toFile "dep-src" "dep-payload";
  appSrc = builtins.toFile "app-src" "app-payload";
  dep = derivation {{
    name = "dep";
    system = "x86_64-linux";
    builder = "/bin/sh";
    src = depSrc;
  }};
  app = derivation {{
    name = "app";
    system = "x86_64-linux";
    builder = "/bin/sh";
    inherit dep;
    src = appSrc;
  }};
in {body}
"#
        )
    };
    let app_expr = mk_expr("app");
    let dep_expr = mk_expr("dep");
    let both_expr = mk_expr("{ inherit app dep; }");

    // Initial cold build records dep's output and derivation paths.
    let _ = ok(env
        .cmd()
        .args(["build", "--builder", &server.url, "-E", &app_expr]));
    let (dep_drv, dep_out) = {
        let bs = builder.lock().unwrap();
        let dep = bs.builds[0]
            .builds
            .iter()
            .find(|b| b.derivation_path.as_option().unwrap().name.as_deref() == Some("dep.drv"))
            .unwrap();
        (
            dep.derivation_path.as_option().unwrap().clone(),
            static_realised(&dep.outputs)[0]
                .store_path
                .as_option()
                .unwrap()
                .clone(),
        )
    };
    let dep_drv_digest = digest20(dep_drv.digest.as_deref().unwrap());
    let reset = |require_drvs: bool, keep_dep_drv: bool| {
        let mut st = store.lock().unwrap();
        st.objects.clear();
        st.uploaded.clear();
        st.queried_digests.clear();
        let insert = |st: &mut StoreState, sp: &sp::StorePath| {
            st.objects.insert(
                digest20(sp.digest.as_deref().unwrap()),
                StoredObj {
                    info: ObjectInfo {
                        store_path: MessageField::some(sp.clone()),
                        ..ObjectInfo::default()
                    },
                    payload: StoredPayload::Inline(Bytes::from_static(b"cached")),
                },
            );
        };
        insert(&mut st, &dep_out);
        if keep_dep_drv {
            insert(&mut st, &dep_drv);
        }
        drop(st);
        let mut bs = builder.lock().unwrap();
        bs.requires_input_derivations = require_drvs;
        bs.builds.clear();
    };
    let uploaded_names = || -> Vec<String> {
        store
            .lock()
            .unwrap()
            .uploaded
            .iter()
            .map(|u| {
                u.header
                    .info
                    .as_option()
                    .unwrap()
                    .store_path
                    .as_option()
                    .unwrap()
                    .name
                    .clone()
                    .unwrap()
            })
            .collect()
    };

    // 1. Default (false): prune dep by output alone without querying dep.drv.
    reset(false, false);
    let _ = ok(env.cmd().args([
        "build",
        "--no-cache",
        "--builder",
        &server.url,
        "-E",
        &app_expr,
    ]));
    {
        let st = store.lock().unwrap();
        assert!(!st.queried_digests.contains(&dep_drv_digest));
        drop(st);
        assert_eq!(uploaded_names(), ["app-src"]);
        let bs = builder.lock().unwrap();
        let rec = &bs.builds[0];
        assert_eq!(rec.pruned.len(), 1);
        assert_eq!(rec.builds.len(), 1);
        assert_eq!(
            rec.pruned[0]
                .hash_derivation_modulo
                .as_deref()
                .map(<[u8]>::len),
            Some(32)
        );
    }

    // 2. true, dep.drv absent: send dep as BuildNode and upload dep-src.
    reset(true, false);
    let _ = ok(env.cmd().args([
        "build",
        "--no-cache",
        "--builder",
        &server.url,
        "-E",
        &app_expr,
    ]));
    {
        let mut names = uploaded_names();
        names.sort();
        assert_eq!(names, ["app-src", "dep-src"]);
        let bs = builder.lock().unwrap();
        let rec = &bs.builds[0];
        assert!(rec.pruned.is_empty());
        assert_eq!(rec.builds.len(), 2);
        for b in &rec.builds {
            assert_eq!(
                b.hash_derivation_modulo.as_deref().map(<[u8]>::len),
                Some(32)
            );
        }
    }

    // 3. true, dep.drv present: still prune dep and skip dep-src.
    reset(true, true);
    let _ = ok(env
        .cmd()
        .args(["build", "--builder", &server.url, "-E", &app_expr]));
    {
        assert_eq!(uploaded_names(), ["app-src"]);
        let bs = builder.lock().unwrap();
        let rec = &bs.builds[0];
        assert_eq!(rec.pruned.len(), 1);
        assert_eq!(rec.builds.len(), 1);
    }

    // 4. true, dep.drv absent, dep is the sole root target: still prune dep.
    reset(true, false);
    let _ = ok(env
        .cmd()
        .args(["build", "--builder", &server.url, "-E", &dep_expr]));
    {
        assert!(uploaded_names().is_empty());
        let bs = builder.lock().unwrap();
        let rec = &bs.builds[0];
        assert_eq!(rec.pruned.len(), 1);
        assert!(rec.builds.is_empty());
    }

    // 5. true, dep.drv absent, both app and dep are roots: dep is needed as an
    // input of app, so dep is sent as BuildNode and dep-src is uploaded.
    reset(true, false);
    let _ = ok(env
        .cmd()
        .args(["build", "--builder", &server.url, "-E", &both_expr]));
    {
        let mut names = uploaded_names();
        names.sort();
        assert_eq!(names, ["app-src", "dep-src"]);
        let bs = builder.lock().unwrap();
        let rec = &bs.builds[0];
        assert!(rec.pruned.is_empty());
        assert_eq!(rec.builds.len(), 2);
    }
}

#[test]
fn fetch_rejects_unsolicited_local_hint_and_substitute_and_readonly() {
    let tmp = tempfile::tempdir().unwrap();
    let local_file = tmp.path().join("secret");
    fs::write(&local_file, b"nope").unwrap();
    let sp = StorePath::from_base_name("00000000000000000000000000000000-out").unwrap();
    let missing = StorePath::from_base_name("22222222222222222222222222222222-miss").unwrap();

    let store = Arc::new(Mutex::new(StoreState {
        writable: false,
        serves_local_paths: true,
        force_local_hint_on_get: true,
        ..StoreState::default()
    }));
    {
        let mut st = store.lock().unwrap();
        let key = nix32_decode_fixed::<20>(sp.hash_part()).unwrap();
        st.objects.insert(
            key,
            StoredObj {
                info: ObjectInfo {
                    store_path: MessageField::some(sp_proto(&sp)),
                    ..ObjectInfo::default()
                },
                payload: StoredPayload::Local(local_file),
            },
        );
    }
    let builder = Arc::new(Mutex::new(BuildState::default()));
    let server = RunningServer::http(combined_router(Arc::clone(&store), builder));

    let transport = Transport::parse(&server.url).unwrap();
    let mut b = backend::open(&transport, &Options::default(), &mut |_| {}).unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();

    assert!(matches!(
        b.fetch(&sp.to_string(), &dest),
        Err(Error::Protocol(_))
    ));
    assert!(matches!(
        b.fetch(&missing.to_string(), &dest),
        Err(Error::Local(inner)) if matches!(*inner, Error::Store(_))
    ));

    // EnsureObjects succeeds, then surfaces server-side errors.
    b.substitute(slice::from_ref(&missing), &mut |_| {})
        .unwrap();
    store.lock().unwrap().fail_ensure = true;
    assert!(matches!(
        b.substitute(slice::from_ref(&missing), &mut |_| {}),
        Err(Error::Store(_))
    ));

    // Read-only store rejects uploads cleanly.
    let env = bin();
    let res = env
        .cmd()
        .args([
            "build",
            "--builder",
            &server.url,
            "-E",
            r#"derivation { name = "ro"; system = "x86_64-linux"; builder = "/bin/sh"; f = builtins.toFile "a" "b"; }"#,
        ])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(
        String::from_utf8_lossy(&res.stderr).contains("read-only"),
        "stderr={}",
        String::from_utf8_lossy(&res.stderr)
    );
}
