//! Reference `iets-store-mock` external store helper over gRPC (Unix socket).
//!
//! Binds `IETS_STORE_HELPER_SOCKET` (or loopback TCP on non-Unix), prints the
//! readiness banner on stdout, and serves `iets.store.helper.v1.StoreHelper`
//! via `tonic`. Receives the store URI privately in `HelloRequest.store_uri`.

use std::process;

#[cfg(target_os = "wasi")]
fn main() {
    eprintln!("iets-store-mock is unavailable on WASI");
    process::exit(1);
}

#[cfg(not(target_os = "wasi"))]
mod server {
    use std::collections::{BTreeMap, HashMap};
    use std::io::{self, Cursor, Write};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;
    use std::{env, error, process, vec};

    use iets::remote::external::proto::store_helper_server::{StoreHelper, StoreHelperServer};
    use iets::remote::external::proto::{
        BuildBatchDone, BuildBatchRequest, BuildEvent, BuildLogChunk, BuildLogLine, BuildOutput,
        BuildPhase, BuildProgress, BuildStarted, BuildStatus, BuildTarget, Capability, FetchChunk,
        FetchDone, FetchMaterialized, FetchOutputsEvent, FetchOutputsRequest, GetBuildLogRequest,
        HelloRequest, HelloResponse, PathInfoEntry, QueryMissingRequest, QueryMissingResponse,
        QueryPathInfoRequest, ShutdownRequest, ShutdownResponse, UploadChunk, UploadItemStart,
        UploadKind, UploadSummary, build_batch_request, build_event, fetch_outputs_event,
        upload_chunk, upload_item_start,
    };
    use iets::remote::external::{
        DEFAULT_MAX_FRAME_BYTES, HANDSHAKE_PREFIX, PROTOCOL_VERSION, SOCKET_ENV_VAR, TOKEN_ENV_VAR,
        TOKEN_HEADER,
    };
    use iets::store::drv::Derivation;
    use iets::store::hash::{HashAlgo, hash_bytes};
    use iets::store::nar::{FileType, dump_path, dump_string, restore_path};
    use iets::store::path::{StorePath, make_output_path};

    use prost::Message;
    use tokio::sync::mpsc::error::SendError;
    use tokio::sync::{Mutex, Notify, mpsc};
    use tokio_stream::StreamExt;
    use tokio_stream::wrappers::ReceiverStream;
    use tonic::service::interceptor::InterceptedService;
    use tonic::{Request, Response, Status, Streaming, transport::Server};

    /// The faults a test asks for in the store URI's query, one name each.
    #[derive(Default, Clone)]
    struct Mode {
        /// The store URI itself, credentials and all.
        uri: String,
        bad_version: Option<u32>,
        max_frame: Option<u32>,
        oversized: bool,
        slow_cancel: bool,
        crash_on_build: bool,
        fail_drv: Option<String>,
        /// A failed build's log line and `BuildStatus.reason` repeat `uri`, as
        /// a careless helper's might.
        echo_uri: bool,
        materialized: bool,
        escape_materialized: bool,
        interleaved_fetch: bool,
        /// `FetchOutputs` streams every NAR, then ends with `FetchDone(ok=false)`.
        fetch_not_ok: bool,
        /// `BuildBatch` also fails a derivation the batch did not ask for.
        stray_status: bool,
        hang_shutdown: bool,
        no_handoff: bool,
        seed_path: Option<String>,
        seed_text: Option<String>,
    }

    impl Mode {
        fn from_uri(uri: &str) -> Self {
            let mut m = Self {
                uri: uri.to_string(),
                ..Self::default()
            };
            let Some((_, query)) = uri.split_once('?') else {
                return m;
            };
            let is_true = |v: &str| matches!(v, "1" | "true");
            for pair in query.split('&') {
                if pair.is_empty() {
                    continue;
                }
                let (k, v) = pair.split_once('=').unwrap_or((pair, "1"));
                match k {
                    "bad_version" => m.bad_version = v.parse().ok(),
                    "max_frame" => m.max_frame = v.parse().ok(),
                    "oversized" => m.oversized = is_true(v),
                    "slow_cancel" => m.slow_cancel = is_true(v),
                    "crash_on_build" => m.crash_on_build = is_true(v),
                    "fail_drv" => m.fail_drv = Some(v.to_string()),
                    "echo_uri" => m.echo_uri = is_true(v),
                    "materialized" => m.materialized = is_true(v),
                    "escape_materialized" => m.escape_materialized = is_true(v),
                    "interleaved_fetch" => m.interleaved_fetch = is_true(v),
                    "fetch_not_ok" => m.fetch_not_ok = is_true(v),
                    "stray_status" => m.stray_status = is_true(v),
                    "hang_shutdown" => m.hang_shutdown = is_true(v),
                    "no_handoff" => m.no_handoff = is_true(v),
                    "seed_path" => m.seed_path = Some(v.to_string()),
                    "seed_text" => m.seed_text = Some(v.to_string()),
                    _ => {}
                }
            }
            m
        }
    }

    /// A store object: the path info `QueryPathInfo` answers with, and its NAR.
    struct StoredObject {
        info: PathInfoEntry,
        nar: Vec<u8>,
    }

    #[derive(Default)]
    struct InnerState {
        mode: Mode,
        /// The message size `Hello` negotiated.
        frame: usize,
        objects: HashMap<String, StoredObject>,
        logs: HashMap<String, Vec<u8>>,
    }

    impl InnerState {
        fn apply_mode(&mut self, mode: Mode) {
            if let Some(sp) = &mode.seed_path {
                let text = mode
                    .seed_text
                    .clone()
                    .unwrap_or_else(|| "seeded-from-mock-helper".to_string());
                self.insert_file_object(sp, text.as_bytes(), Vec::new(), String::new());
                self.logs.insert(
                    sp.clone(),
                    format!("seeded build log for {sp}\n").into_bytes(),
                );
            }
            self.mode = mode;
        }

        fn insert_file_object(
            &mut self,
            store_path: &str,
            content: &[u8],
            references: Vec<String>,
            deriver: String,
        ) {
            let mut nar = Vec::new();
            dump_string(content, &mut nar).expect("dump_string");
            let nar_hash = hash_bytes(HashAlgo::Sha256, &nar);
            let info = PathInfoEntry {
                references,
                deriver,
                ca: format!("fixed:r:sha256:{}", nar_hash.to_nix32()),
                ..PathInfoEntry::default()
            };
            self.store(store_path.to_string(), info, nar);
        }

        /// Stores `nar` under `store_path`, with `info`'s hash and size set from it.
        fn store(&mut self, store_path: String, info: PathInfoEntry, nar: Vec<u8>) {
            let info = PathInfoEntry {
                store_path: store_path.clone(),
                found: true,
                nar_hash: hash_bytes(HashAlgo::Sha256, &nar).bytes().to_vec(),
                nar_size: nar.len() as u64,
                ..info
            };
            self.objects.insert(store_path, StoredObject { info, nar });
        }

        /// An uploaded item, once its NAR (a drv's is that of its ATerm)
        /// matches the hash and size it was announced with.
        fn commit(&mut self, item: UploadItemStart, bytes: Vec<u8>) -> Result<(), Status> {
            let nar = if item.kind == UploadKind::Drv as i32 {
                let mut nar = Vec::new();
                dump_string(&bytes, &mut nar).map_err(|e| Status::internal(e.to_string()))?;
                nar
            } else {
                bytes
            };
            if nar.len() as u64 != item.nar_size
                || hash_bytes(HashAlgo::Sha256, &nar).bytes() != item.nar_hash.as_slice()
            {
                return Err(Status::invalid_argument(format!(
                    "'{}' does not match its NAR hash and size",
                    item.store_path
                )));
            }
            let info = PathInfoEntry {
                references: item.references,
                deriver: item.deriver,
                sigs: item.sigs,
                ca: item.ca,
                ..PathInfoEntry::default()
            };
            self.store(item.store_path, info, nar);
            Ok(())
        }

        /// The outputs `drv_path` builds for `wanted`, every declared one when
        /// it is empty, or why it cannot build them. The derivation is read
        /// from the store, however it got there.
        fn outputs(
            &self,
            drv_path: &str,
            wanted: &[String],
        ) -> Result<BTreeMap<String, String>, String> {
            let obj = self
                .objects
                .get(drv_path)
                .ok_or("the derivation is not in the store")?;
            let aterm = file_contents(&obj.nar).ok_or("the derivation is not a regular file")?;
            let sp = StorePath::parse(drv_path).map_err(|e| e.to_string())?;
            let name = Derivation::name_from_path(&sp).map_err(|e| e.to_string())?;
            let drv = Derivation::parse(&aterm, name).map_err(|e| e.to_string())?;
            let mut outs = BTreeMap::new();
            for (out, decl) in &drv.outputs {
                if !wanted.is_empty() && !wanted.contains(out) {
                    continue;
                }
                let path = match decl.path(&drv.name, out).map_err(|e| e.to_string())? {
                    Some(path) => path,
                    // a floating output: any path the build picks
                    None => {
                        let hash = hash_bytes(HashAlgo::Sha256, drv_path.as_bytes());
                        make_output_path(out, &hash, &drv.name).map_err(|e| e.to_string())?
                    }
                };
                outs.insert(out.clone(), path.to_string());
            }
            match wanted.iter().find(|w| !outs.contains_key(*w)) {
                Some(w) => Err(format!("the derivation has no output '{w}'")),
                None => Ok(outs),
            }
        }
    }

    struct MockService {
        state: Arc<Mutex<InnerState>>,
        shutdown: Arc<Notify>,
    }

    #[tonic::async_trait]
    impl StoreHelper for MockService {
        type QueryPathInfoStream = tokio_stream::Iter<vec::IntoIter<Result<PathInfoEntry, Status>>>;
        type BuildBatchStream = ReceiverStream<Result<BuildEvent, Status>>;
        type FetchOutputsStream = ReceiverStream<Result<FetchOutputsEvent, Status>>;
        type GetBuildLogStream = ReceiverStream<Result<BuildLogChunk, Status>>;

        async fn hello(
            &self,
            req: Request<HelloRequest>,
        ) -> Result<Response<HelloResponse>, Status> {
            let h = req.into_inner();
            let mode = Mode::from_uri(&h.store_uri);
            let mut caps = vec![
                Capability::Build as i32,
                Capability::Substitute as i32,
                Capability::Log as i32,
            ];
            if !mode.no_handoff {
                caps.push(Capability::LocalPathHandoff as i32);
            }
            if mode.materialized || mode.escape_materialized {
                caps.push(Capability::MaterializedFetch as i32);
            }
            let negotiated = mode.max_frame.unwrap_or(h.max_frame_bytes.max(64 * 1024));
            let protocol_version = mode.bad_version.unwrap_or(PROTOCOL_VERSION);
            let mut state = self.state.lock().await;
            // what the client makes of the reply: 0 keeps its offer, and more is
            // lowered to it
            state.frame = match negotiated {
                0 => h.max_frame_bytes,
                n => n.min(h.max_frame_bytes),
            } as usize;
            state.apply_mode(mode);
            Ok(Response::new(HelloResponse {
                protocol_version,
                helper_name: "iets-store-mock".into(),
                helper_version: "0.1.0".into(),
                capabilities: caps,
                max_frame_bytes: negotiated,
                trusted: true,
            }))
        }

        async fn query_missing(
            &self,
            req: Request<QueryMissingRequest>,
        ) -> Result<Response<QueryMissingResponse>, Status> {
            let q = req.into_inner();
            let mut state = self.state.lock().await;
            if state.mode.oversized {
                let big = "x".repeat(state.frame + 16_384);
                return Ok(Response::new(QueryMissingResponse {
                    valid_paths: vec![big],
                    missing_paths: Vec::new(),
                }));
            }
            let mut valid_paths = Vec::new();
            let mut missing_paths = Vec::new();
            for p in &q.store_paths {
                if state.objects.contains_key(p) {
                    valid_paths.push(p.clone());
                } else if q.substitute {
                    state.insert_file_object(
                        p,
                        format!("substituted:{p}").as_bytes(),
                        Vec::new(),
                        String::new(),
                    );
                    valid_paths.push(p.clone());
                } else {
                    missing_paths.push(p.clone());
                }
            }
            Ok(Response::new(QueryMissingResponse {
                valid_paths,
                missing_paths,
            }))
        }

        async fn query_path_info(
            &self,
            req: Request<QueryPathInfoRequest>,
        ) -> Result<Response<Self::QueryPathInfoStream>, Status> {
            let q = req.into_inner();
            let state = self.state.lock().await;
            // a message per path, unknown ones too
            let entries: Vec<_> = q
                .store_paths
                .iter()
                .map(|p| match state.objects.get(p) {
                    Some(obj) => obj.info.clone(),
                    None => PathInfoEntry {
                        store_path: p.clone(),
                        ..PathInfoEntry::default()
                    },
                })
                .map(Ok)
                .collect();
            Ok(Response::new(tokio_stream::iter(entries)))
        }

        async fn upload_objects(
            &self,
            req: Request<Streaming<UploadChunk>>,
        ) -> Result<Response<UploadSummary>, Status> {
            let mut stream = req.into_inner();
            let frame = self.state.lock().await.frame;
            let mut uploaded_bytes = 0u64;
            // the item whose bytes are still arriving as `Data` chunks
            let mut active: Option<(UploadItemStart, Vec<u8>)> = None;
            while let Some(chunk) = stream.next().await {
                match within_frame(frame, chunk?)?.part {
                    Some(upload_chunk::Part::Start(mut item)) => {
                        if let Some((prev, bytes)) = active.take() {
                            self.state.lock().await.commit(prev, bytes)?;
                        }
                        let bytes = match item.payload.take() {
                            Some(upload_item_start::Payload::InlinePayload(bytes)) => bytes,
                            Some(upload_item_start::Payload::LocalPath(local)) => {
                                tokio::task::spawn_blocking(move || {
                                    let mut nar = Vec::new();
                                    let mut keep = |_: &Path, _: FileType| true;
                                    dump_path(Path::new(&local), &mut nar, &mut keep)?;
                                    io::Result::Ok(nar)
                                })
                                .await
                                .map_err(|e| Status::internal(e.to_string()))?
                                .map_err(|e| Status::internal(e.to_string()))?
                            }
                            None => {
                                active = Some((item, Vec::new()));
                                continue;
                            }
                        };
                        uploaded_bytes += bytes.len() as u64;
                        self.state.lock().await.commit(item, bytes)?;
                    }
                    Some(upload_chunk::Part::Data(bytes)) => {
                        uploaded_bytes += bytes.len() as u64;
                        let Some((_, buf)) = active.as_mut() else {
                            return Err(Status::invalid_argument(
                                "UploadChunk.data without UploadItemStart",
                            ));
                        };
                        buf.extend_from_slice(&bytes);
                    }
                    None => return Err(Status::invalid_argument("empty UploadChunk")),
                }
            }
            if let Some((prev, bytes)) = active.take() {
                self.state.lock().await.commit(prev, bytes)?;
            }
            Ok(Response::new(UploadSummary { uploaded_bytes }))
        }

        async fn build_batch(
            &self,
            req: Request<Streaming<BuildBatchRequest>>,
        ) -> Result<Response<Self::BuildBatchStream>, Status> {
            let (mode, frame) = {
                let st = self.state.lock().await;
                (st.mode.clone(), st.frame)
            };
            if mode.crash_on_build {
                let _ = io::stderr()
                    .write_all(b"\xff\xfe mock-helper: simulated fatal crash during build\n");
                let _ = io::stderr().flush();
                process::exit(42);
            }
            let targets = read_batch(req.into_inner(), frame).await?;
            {
                let st = self.state.lock().await;
                if let Some(t) = targets
                    .iter()
                    .find(|t| !st.objects.contains_key(&t.drv_path))
                {
                    return Err(Status::failed_precondition(format!(
                        "'{}' is not in the store",
                        t.drv_path
                    )));
                }
            }

            let state = Arc::clone(&self.state);
            let (tx, rx) = mpsc::channel(32);
            // a closed stream (the client cancelled) just ends the batch
            tokio::spawn(async move {
                let _ = run_batch(targets, mode, state, tx).await;
            });
            Ok(Response::new(ReceiverStream::new(rx)))
        }

        async fn fetch_outputs(
            &self,
            req: Request<FetchOutputsRequest>,
        ) -> Result<Response<Self::FetchOutputsStream>, Status> {
            let f = req.into_inner();
            let (mode, frame) = {
                let st = self.state.lock().await;
                (st.mode.clone(), st.frame)
            };
            let state = Arc::clone(&self.state);
            let (tx, rx) = mpsc::channel(16);

            tokio::spawn(async move {
                for (idx, p) in f.store_paths.iter().enumerate() {
                    if mode.escape_materialized && f.allow_materialized {
                        let _ = tx
                            .send(Ok(FetchOutputsEvent {
                                event: Some(fetch_outputs_event::Event::Materialized(
                                    FetchMaterialized {
                                        path_index: idx as u32,
                                        local_path: Path::new(&f.dest_dir)
                                            .with_file_name("outside")
                                            .to_string_lossy()
                                            .into_owned(),
                                    },
                                )),
                            }))
                            .await;
                        continue;
                    }
                    if mode.interleaved_fetch {
                        let _ = tx
                            .send(Ok(FetchOutputsEvent {
                                event: Some(fetch_outputs_event::Event::Chunk(FetchChunk {
                                    path_index: 1,
                                    nar_chunk: b"bad".to_vec(),
                                    eof: false,
                                })),
                            }))
                            .await;
                        return;
                    }

                    let nar = {
                        let st = state.lock().await;
                        st.objects.get(p).map(|o| o.nar.clone())
                    };
                    let Some(nar) = nar else {
                        let _ = tx
                            .send(Err(Status::not_found(format!(
                                "store path '{p}' not found in mock store"
                            ))))
                            .await;
                        return;
                    };

                    if mode.materialized && f.allow_materialized && !f.dest_dir.is_empty() {
                        let base = StorePath::parse(p)
                            .map(|sp| sp.base_name().to_string())
                            .unwrap_or_else(|_| format!("item-{idx}"));
                        let dest = Path::new(&f.dest_dir).join(base);
                        let dest_clone = dest.clone();
                        let restored = tokio::task::spawn_blocking(move || {
                            restore_path(&mut Cursor::new(nar), &dest_clone)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r.map_err(|e| e.to_string()));
                        let event = match restored {
                            Ok(()) => Ok(FetchOutputsEvent {
                                event: Some(fetch_outputs_event::Event::Materialized(
                                    FetchMaterialized {
                                        path_index: idx as u32,
                                        local_path: dest.to_string_lossy().into_owned(),
                                    },
                                )),
                            }),
                            Err(e) => Err(Status::internal(e)),
                        };
                        let failed = event.is_err();
                        if tx.send(event).await.is_err() || failed {
                            return;
                        }
                        continue;
                    }

                    // room for the envelope inside the message size Hello negotiated
                    let chunk_size = frame.saturating_sub(1024).clamp(1024, 16 * 1024);
                    let total_chunks = nar.len().div_ceil(chunk_size).max(1);
                    for (ci, slice) in nar.chunks(chunk_size).enumerate() {
                        if tx
                            .send(Ok(FetchOutputsEvent {
                                event: Some(fetch_outputs_event::Event::Chunk(FetchChunk {
                                    path_index: idx as u32,
                                    nar_chunk: slice.to_vec(),
                                    eof: ci + 1 == total_chunks,
                                })),
                            }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                let ok = !mode.fetch_not_ok;
                let _ = tx
                    .send(Ok(FetchOutputsEvent {
                        event: Some(fetch_outputs_event::Event::Done(FetchDone { ok })),
                    }))
                    .await;
            });

            Ok(Response::new(ReceiverStream::new(rx)))
        }

        async fn get_build_log(
            &self,
            req: Request<GetBuildLogRequest>,
        ) -> Result<Response<Self::GetBuildLogStream>, Status> {
            let path = req.into_inner().path;
            let bytes = {
                let st = self.state.lock().await;
                st.logs.get(&path).cloned()
            };
            let Some(bytes) = bytes else {
                return Err(Status::not_found(format!("no build log for '{path}'")));
            };
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                // small, so a URI in a log spans chunks, as it may from any helper
                for slice in bytes.chunks(16) {
                    if tx
                        .send(Ok(BuildLogChunk {
                            data: slice.to_vec(),
                        }))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
            Ok(Response::new(ReceiverStream::new(rx)))
        }

        async fn shutdown(
            &self,
            _req: Request<ShutdownRequest>,
        ) -> Result<Response<ShutdownResponse>, Status> {
            if self.state.lock().await.mode.hang_shutdown {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            self.shutdown.notify_one();
            Ok(Response::new(ShutdownResponse {}))
        }
    }

    /// The contents of `nar` when it is one non-executable file, as a `.drv`'s is.
    fn file_contents(nar: &[u8]) -> Option<Vec<u8>> {
        let mut empty = Vec::new();
        dump_string(b"", &mut empty).ok()?;
        // an empty file's NAR, less its contents' 8-byte length and the 16-byte ")"
        let rest = nar.strip_prefix(&empty[..empty.len() - 24])?;
        let len = usize::try_from(u64::from_le_bytes(rest.get(..8)?.try_into().ok()?)).ok()?;
        let contents = rest.get(8..8usize.checked_add(len)?)?.to_vec();
        let mut again = Vec::new();
        dump_string(&contents, &mut again).ok()?;
        (again == nar).then_some(contents)
    }

    /// `msg`, unless it is above the negotiated message size, which a helper
    /// whose server decodes at that size would refuse too.
    fn within_frame<M: Message>(frame: usize, msg: M) -> Result<M, Status> {
        match msg.encoded_len() {
            len if len > frame => Err(Status::out_of_range(format!(
                "a {len}-byte message, above the negotiated {frame}"
            ))),
            _ => Ok(msg),
        }
    }

    /// A `BuildBatch` request's targets once the client half-closes: options
    /// first, then targets, each `drv_path` once with the union of the outputs
    /// its entries name (none: every output).
    async fn read_batch(
        mut stream: Streaming<BuildBatchRequest>,
        frame: usize,
    ) -> Result<Vec<BuildTarget>, Status> {
        let first = match stream.next().await {
            Some(msg) => within_frame(frame, msg?)?.part,
            None => None,
        };
        let Some(build_batch_request::Part::Options(_)) = first else {
            return Err(Status::invalid_argument(
                "BuildBatch must start with BuildOptions",
            ));
        };
        let mut targets: Vec<BuildTarget> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        while let Some(msg) = stream.next().await {
            let Some(build_batch_request::Part::Targets(more)) = within_frame(frame, msg?)?.part
            else {
                return Err(Status::invalid_argument(
                    "BuildBatch carries BuildOptions once, then BuildTargets",
                ));
            };
            for t in more.targets {
                let Some(&i) = index.get(&t.drv_path) else {
                    index.insert(t.drv_path.clone(), targets.len());
                    targets.push(t);
                    continue;
                };
                let have = &mut targets[i].outputs;
                if have.is_empty() || t.outputs.is_empty() {
                    have.clear();
                    continue;
                }
                for out in t.outputs {
                    if !have.contains(&out) {
                        have.push(out);
                    }
                }
            }
        }
        Ok(targets)
    }

    type Events = mpsc::Sender<Result<BuildEvent, Status>>;

    /// Builds `targets`, streaming their events into `tx`.
    async fn run_batch(
        targets: Vec<BuildTarget>,
        mode: Mode,
        state: Arc<Mutex<InnerState>>,
        tx: Events,
    ) -> Result<(), SendError<Result<BuildEvent, Status>>> {
        let send = |event: build_event::Event| tx.send(Ok(BuildEvent { event: Some(event) }));
        let total = targets.len() as u64;
        let (mut done, mut failed) = (0u64, 0u64);
        for target in &targets {
            let drv_path = target.drv_path.clone();
            send(build_event::Event::Started(BuildStarted {
                drv_path: drv_path.clone(),
                machine_name: "mock-builder".into(),
            }))
            .await?;
            send(build_event::Event::Progress(BuildProgress {
                done,
                expected: total,
                running: 1,
                failed,
            }))
            .await?;
            send(build_event::Event::Phase(BuildPhase {
                drv_path: drv_path.clone(),
                phase: "buildPhase".into(),
            }))
            .await?;
            if mode.slow_cancel {
                tokio::select! {
                    () = tx.closed() => return Ok(()),
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
            let built = if mode
                .fail_drv
                .as_ref()
                .is_some_and(|needle| drv_path.contains(needle))
            {
                Err("mock build failure".to_string())
            } else {
                state.lock().await.outputs(&drv_path, &target.outputs)
            };
            let built = built.map_err(|why| {
                if mode.echo_uri {
                    format!("{why} on '{}'", mode.uri)
                } else {
                    why
                }
            });
            let log_line = match &built {
                Err(why) => format!("error: mock building failed for {drv_path}: {why}"),
                Ok(_) => format!("mock building {drv_path}"),
            };
            send(build_event::Event::LogLine(BuildLogLine {
                drv_path: drv_path.clone(),
                line: log_line.as_bytes().to_vec(),
            }))
            .await?;
            let outs = built.clone().unwrap_or_default();
            {
                let mut st = state.lock().await;
                let full_log = format!("log-start\n{log_line}\nlog-end\n");
                st.logs
                    .insert(drv_path.clone(), full_log.clone().into_bytes());
                for (out_name, out_str) in &outs {
                    let payload = mode
                        .seed_text
                        .clone()
                        .unwrap_or_else(|| format!("built:{drv_path}:{out_name}"));
                    st.insert_file_object(
                        out_str,
                        payload.as_bytes(),
                        Vec::new(),
                        drv_path.clone(),
                    );
                    st.logs
                        .insert(out_str.clone(), full_log.clone().into_bytes());
                }
            }
            for (out_name, out_str) in outs {
                send(build_event::Event::Output(BuildOutput {
                    drv_path: drv_path.clone(),
                    output_name: out_name,
                    store_path: out_str,
                }))
                .await?;
            }
            let status = match built {
                Err(reason) => {
                    failed += 1;
                    BuildStatus {
                        drv_path,
                        ok: false,
                        reason,
                        exit_code: 1,
                    }
                }
                Ok(_) => {
                    done += 1;
                    BuildStatus {
                        drv_path,
                        ok: true,
                        reason: String::new(),
                        exit_code: 0,
                    }
                }
            };
            send(build_event::Event::Status(status)).await?;
        }
        if mode.stray_status {
            failed += 1;
            send(build_event::Event::Status(BuildStatus {
                drv_path: "/nix/store/00000000000000000000000000000000-stray.drv".into(),
                ok: false,
                reason: "a derivation no one asked for".into(),
                exit_code: 1,
            }))
            .await?;
        }
        send(build_event::Event::Progress(BuildProgress {
            done,
            expected: total,
            running: 0,
            failed,
        }))
        .await?;
        send(build_event::Event::Done(BuildBatchDone { ok: failed == 0 })).await
    }

    pub async fn run() -> Result<(), Box<dyn error::Error>> {
        let state = Arc::new(Mutex::new(InnerState::default()));
        let shutdown = Arc::new(Notify::new());
        let svc = MockService {
            state,
            shutdown: Arc::clone(&shutdown),
        };
        let server = StoreHelperServer::new(svc)
            .max_decoding_message_size(DEFAULT_MAX_FRAME_BYTES)
            .max_encoding_message_size(DEFAULT_MAX_FRAME_BYTES * 2);
        // a session token, when iets gives one, must come with every request;
        // over TCP, which any local process can reach, there must be one
        #[cfg(unix)]
        let token = env::var(TOKEN_ENV_VAR).ok();
        #[cfg(not(unix))]
        let token = Some(env::var(TOKEN_ENV_VAR).map_err(|e| format!("{TOKEN_ENV_VAR}: {e}"))?);
        let server = InterceptedService::new(server, move |req: Request<()>| {
            let sent = req
                .metadata()
                .get(TOKEN_HEADER)
                .and_then(|v| v.to_str().ok());
            match &token {
                Some(want) if sent != Some(want.as_str()) => Err(Status::unauthenticated(format!(
                    "missing or wrong {TOKEN_HEADER}"
                ))),
                _ => Ok(req),
            }
        });

        #[cfg(unix)]
        {
            let sock_path = env::var(SOCKET_ENV_VAR)?;
            let listener = tokio::net::UnixListener::bind(&sock_path)?;
            println!("{HANDSHAKE_PREFIX}unix:{sock_path}");
            io::stdout().flush()?;

            let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
            Server::builder()
                .serve_with_incoming_shutdown(server, incoming, shutdown.notified())
                .await?;
        }

        #[cfg(not(unix))]
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            println!("{HANDSHAKE_PREFIX}tcp://{addr}");
            io::stdout().flush()?;

            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            Server::builder()
                .serve_with_incoming_shutdown(server, incoming, shutdown.notified())
                .await?;
        }
        Ok(())
    }
}

#[cfg(not(target_os = "wasi"))]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = server::run().await {
        eprintln!("iets-store-mock: {e}");
        process::exit(1);
    }
}
