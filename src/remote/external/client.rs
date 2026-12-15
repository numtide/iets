//! External store helper gRPC client (`iets-store-<scheme>`).
//!
//! Spawns `iets-store-<scheme>`, connects over a private `0700` Unix
//! domain socket (loopback TCP on non-Unix), and speaks
//! `iets.store.helper.v1.StoreHelper` via `tonic`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write};
#[cfg(not(unix))]
use std::net::SocketAddrV4;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc as std_mpsc};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use std::{mem, result, thread};

use memchr::memmem;
use prost::{Message, length_delimiter_len};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint, Uri};

use crate::build::backend::{Job, Status};
use crate::error::{Error, Result};
use crate::fetch::http::Compression;
use crate::remote::event::{Event, Log, Phase, Started, Stopped};
use crate::remote::grpc::causes;
use crate::remote::plan::{DrvHashes, Object};
use crate::remote::worker::wire::source_ca;
use crate::remote::worker::{Options, failed_event};
use crate::store::hash::{Hash, HashAlgo, Hasher};
use crate::store::nar::{FileType, dump_path, restore_path};
use crate::store::path::StorePath;
use crate::store::source::Src;

use super::config::ExternalConfig;
use super::proto::store_helper_client::StoreHelperClient;
use super::proto::{
    BuildBatchRequest, BuildOptions, BuildTarget, BuildTargets, Capability, FetchOutputsRequest,
    GetBuildLogRequest, HelloRequest, HelloResponse, PathInfoEntry, QueryMissingRequest,
    QueryMissingResponse, QueryPathInfoRequest, ShutdownRequest, UploadChunk, UploadItemStart,
    UploadKind, build_batch_request, build_event, fetch_outputs_event, upload_chunk,
    upload_item_start,
};

/// Wire protocol version supported by this build of `iets`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Environment variable carrying the helper's private Unix socket path.
pub const SOCKET_ENV_VAR: &str = "IETS_STORE_HELPER_SOCKET";
/// Environment variable carrying the per-session bearer token on non-Unix TCP loopback.
pub const TOKEN_ENV_VAR: &str = "IETS_STORE_HELPER_TOKEN";
/// gRPC metadata header carrying the `TOKEN_ENV_VAR` value on every request.
pub const TOKEN_HEADER: &str = "x-iets-helper-token";
/// Required prefix of the helper's single stdout readiness line.
pub const HANDSHAKE_PREFIX: &str = "iets-store-helper/1 ";
/// Default maximum gRPC message size offered during `Hello` (16 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Minimum negotiated gRPC message size (4 KiB).
const MIN_FRAME_BYTES: usize = 4 * 1024;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_RPC_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_EXIT_GRACE: Duration = Duration::from_millis(200);
const MAX_HANDSHAKE_LINE_BYTES: usize = 4096;
const MAX_STDERR_BYTES: usize = 16 * 1024;
/// How long an error after a transport failure waits for a crashed helper's
/// last stderr to arrive, short of its EOF.
const STDERR_SETTLE: Duration = Duration::from_millis(250);
const INLINE_THRESHOLD_BYTES: usize = 256 * 1024;
const STREAM_CHUNK_BYTES: usize = 256 * 1024;
const UPLOAD_CHANNEL_DEPTH: usize = 4;

/// Non-secret build options forwarded to helpers in `HelloRequest.options`.
const ALLOWED_HELLO_OPTIONS: &[&str] = &[
    "build-timeout",
    "cores",
    "fallback",
    "keep-going",
    "max-jobs",
    "max-silent-time",
    "sandbox",
    "sandbox-fallback",
    "substitute",
];

/// Streaming NAR chunk sink: `(path_index, chunk_bytes)`.
type NarChunkSink<'a> = &'a mut dyn FnMut(usize, &[u8]) -> io::Result<()>;

/// Callbacks for streaming `BuildBatch` events.
pub struct BuildCallbacks<'a> {
    pub on_event: &'a mut dyn FnMut(Event),
    pub on_progress: &'a mut dyn FnMut(u64, u64, u64, u64),
}

/// What a `BuildBatch` reported: every target's status, and the outputs of
/// the ones that built.
pub struct Built {
    pub statuses: HashMap<String, Status>,
    pub outputs: HashMap<String, BTreeMap<String, String>>,
}

/// One step of a `FetchOutputs` stream, once its order and size are checked.
enum FetchStep<'a> {
    Chunk(&'a [u8]),
    /// The NAR of the current path ended and matched its expected hash.
    End,
    Materialized(&'a str),
}

/// Expected NAR integrity metadata verified on every fetched store object.
#[derive(Debug, Clone)]
pub struct ExpectedNar {
    pub nar_hash: Hash,
    pub nar_size: u64,
}

/// Capabilities and identity negotiated during `Hello`.
#[derive(Debug, Clone)]
pub struct HelperInfo {
    /// Resolved executable name (used in diagnostics; never overridden by the helper).
    pub helper_name: String,
    pub helper_version: String,
    pub capabilities: HashSet<Capability>,
    pub max_frame_bytes: usize,
    pub trusted: bool,
}

impl HelperInfo {
    pub fn has(&self, cap: Capability) -> bool {
        self.capabilities.contains(&cap)
    }
}

/// Handle allowing another thread to cancel an in-flight `BuildBatch` RPC via
/// native HTTP/2 `RST_STREAM`.
#[derive(Clone)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelHandle {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Cancels the active `BuildBatch` stream (dropping the gRPC stream sends
    /// HTTP/2 `RST_STREAM` to the helper).
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
}

/// Puts the session's token in `TOKEN_HEADER` on every request: over loopback
/// TCP it is how a helper tells its own iets from any other local process. A
/// Unix socket in a private directory needs none, so the header is omitted.
#[derive(Clone)]
struct HelperAuth(Option<MetadataValue<Ascii>>);

impl Interceptor for HelperAuth {
    fn call(
        &mut self,
        mut req: tonic::Request<()>,
    ) -> result::Result<tonic::Request<()>, tonic::Status> {
        if let Some(token) = &self.0 {
            req.metadata_mut().insert(TOKEN_HEADER, token.clone());
        }
        Ok(req)
    }
}

type Stub = StoreHelperClient<InterceptedService<Channel, HelperAuth>>;

fn make_stub(channel: Channel, auth: &HelperAuth, max_frame: usize) -> Stub {
    StoreHelperClient::with_interceptor(channel, auth.clone())
        .max_decoding_message_size(max_frame)
        .max_encoding_message_size(max_frame)
}

/// A per-session random token for a loopback TCP helper.
#[cfg(not(unix))]
fn random_token() -> Result<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw)
        .map_err(|e| Error::Protocol(format!("cannot generate helper auth token: {e}")))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// Connected external store helper session over gRPC.
pub struct ExternalClient {
    cfg: ExternalConfig,
    rt: tokio::runtime::Runtime,
    stub: Stub,
    info: HelperInfo,
    child: Child,
    #[cfg(unix)]
    _socket_dir: TempDir,
    stderr: Arc<StderrTail>,
    cancel: CancelHandle,
    closed: bool,
}

impl ExternalClient {
    /// Spawns the helper, waits for its readiness banner, connects over gRPC,
    /// and completes the versioned `Hello` RPC. Off Unix the session also
    /// carries a random token, in the helper's environment and on every RPC.
    pub fn open(cfg: &ExternalConfig, options: &Options) -> Result<ExternalClient> {
        #[cfg(unix)]
        let token = None;
        #[cfg(not(unix))]
        let token = Some(random_token()?);
        Self::open_with(cfg, options, token)
    }

    /// [`Self::open`] with the non-Unix loopback token over this platform's
    /// transport, so tests on Unix exercise sending and checking it.
    #[doc(hidden)]
    pub fn open_with_token(
        cfg: &ExternalConfig,
        options: &Options,
        token: String,
    ) -> Result<ExternalClient> {
        Self::open_with(cfg, options, Some(token))
    }

    fn open_with(
        cfg: &ExternalConfig,
        options: &Options,
        token: Option<String>,
    ) -> Result<ExternalClient> {
        let auth =
            HelperAuth(token.as_deref().map(str::parse).transpose().map_err(|_| {
                Error::Protocol("helper auth token is not valid header text".into())
            })?);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| Error::io("cannot start tokio runtime for store helper", e))?;

        let helper_label = cfg
            .helper
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| cfg.helper.display().to_string());

        // Do not pass store_uri in argv (visible to ps); it arrives privately in HelloRequest.
        let mut cmd = Command::new(&cfg.helper);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        let (socket_dir, expected_endpoint, sock_path) = {
            let (dir, sock) = create_unix_socket_path()?;
            cmd.env(SOCKET_ENV_VAR, &sock);
            let expected = format!("unix:{}", sock.display());
            (dir, expected, sock)
        };

        // a token the parent inherited must not reach a tokenless session
        match &token {
            Some(token) => cmd.env(TOKEN_ENV_VAR, token),
            None => cmd.env_remove(TOKEN_ENV_VAR),
        };

        let mut child_guard = ChildGuard(Some(cmd.spawn().map_err(|e| {
            Error::io(
                format!(
                    "cannot spawn store helper '{}' for '{}'",
                    cfg.helper.display(),
                    cfg.redacted_url()
                ),
                e,
            )
        })?));

        let stdout = child_guard
            .child_mut()
            .stdout
            .take()
            .ok_or_else(|| Error::Protocol("store helper stdout pipe missing".into()))?;
        let stderr = child_guard
            .child_mut()
            .stderr
            .take()
            .ok_or_else(|| Error::Protocol("store helper stderr pipe missing".into()))?;

        let stderr_tail = Arc::new(StderrTail::default());
        let stderr_sink = Arc::clone(&stderr_tail);
        let scrub_cfg = cfg.clone();
        // Detached: never block teardown if a grandchild inherits stderr.
        let _ = thread::Builder::new()
            .name(format!("{helper_label}-stderr"))
            .spawn(move || drain_stderr(stderr, &stderr_sink, &scrub_cfg));
        let stderr_buf = &*stderr_tail;

        let banner = read_handshake_line(stdout, &helper_label, stderr_buf)?;

        #[cfg(unix)]
        let channel = {
            if banner != expected_endpoint {
                return Err(Error::Protocol(format!(
                    "store helper '{helper_label}' announced unexpected endpoint '{banner}' (expected '{expected_endpoint}')"
                )));
            }
            rt.block_on(connect_unix(sock_path)).map_err(|e| {
                with_stderr(
                    format!(
                        "cannot connect to store helper '{helper_label}': {}",
                        causes(&e)
                    ),
                    stderr_buf,
                )
            })?
        };

        #[cfg(not(unix))]
        let channel = {
            let Some(addr) = banner
                .strip_prefix("tcp://")
                .and_then(|s| s.parse::<SocketAddrV4>().ok())
                .filter(|a| a.ip().is_loopback())
            else {
                return Err(Error::Protocol(format!(
                    "store helper '{helper_label}' announced non-loopback endpoint '{banner}'"
                )));
            };
            let ep = Endpoint::from_shared(format!("http://{addr}"))
                .map_err(|e| Error::Protocol(format!("invalid helper endpoint '{banner}': {e}")))?
                .connect_timeout(STARTUP_TIMEOUT);
            rt.block_on(ep.connect()).map_err(|e| {
                with_stderr(
                    format!(
                        "cannot connect to store helper '{helper_label}': {}",
                        causes(&e)
                    ),
                    stderr_buf,
                )
            })?
        };

        let stub = make_stub(channel.clone(), &auth, DEFAULT_MAX_FRAME_BYTES);

        let mut client = ExternalClient {
            cfg: cfg.clone(),
            rt,
            stub,
            info: HelperInfo {
                helper_name: helper_label,
                helper_version: String::new(),
                capabilities: HashSet::new(),
                max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
                trusted: false,
            },
            child: child_guard.disarm(),
            #[cfg(unix)]
            _socket_dir: socket_dir,
            stderr: stderr_tail,
            cancel: CancelHandle::new(),
            closed: false,
        };

        let hello_req = HelloRequest {
            protocol_version: PROTOCOL_VERSION,
            store_uri: cfg.url.clone(),
            system: cfg.system.clone(),
            options: build_hello_options(options),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES as u32,
        };
        let mut hello_stub = client.stub.clone();
        // a helper that never answers is shut down and reaped by `Drop`
        let hello = client
            .rt
            .block_on(async {
                tokio::time::timeout(STARTUP_TIMEOUT, hello_stub.hello(hello_req)).await
            })
            .map_err(|_| {
                with_stderr(
                    format!(
                        "store helper '{}' did not answer Hello within {}s",
                        client.info.helper_name,
                        STARTUP_TIMEOUT.as_secs()
                    ),
                    &client.stderr,
                )
            })?
            .map_err(|s| client.status_error("Hello", &s))?
            .into_inner();

        apply_hello(&mut client.info, hello)?;
        client.stub = make_stub(channel, &auth, client.info.max_frame_bytes);

        Ok(client)
    }

    pub fn config(&self) -> &ExternalConfig {
        &self.cfg
    }

    pub fn info(&self) -> &HelperInfo {
        &self.info
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Returns a thread-safe handle that cancels the active `BuildBatch` RPC.
    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    /// Queries which store paths are valid (and optionally substitutes missing
    /// ones), in as many requests as the negotiated message size needs.
    pub fn query_missing(
        &mut self,
        store_paths: Vec<String>,
        substitute: bool,
    ) -> Result<QueryMissingResponse> {
        // what `substitute` costs at most: a tag and a one-byte value
        let budget = self.info.max_frame_bytes - 2;
        let mut all = QueryMissingResponse::default();
        for store_paths in pack(store_paths, budget, |p| path_len(p)) {
            let req = QueryMissingRequest {
                store_paths,
                substitute,
            };
            let resp = self
                .rt
                .block_on(self.stub.query_missing(req))
                .map_err(|s| self.status_error("QueryMissing", &s))?
                .into_inner();
            all.valid_paths.extend(resp.valid_paths);
            all.missing_paths.extend(resp.missing_paths);
        }
        Ok(all)
    }

    /// Queries path metadata for a batch of store paths, in as many requests
    /// as the negotiated message size needs, each answered one entry a message.
    pub fn query_path_info(&mut self, store_paths: Vec<String>) -> Result<Vec<PathInfoEntry>> {
        let name = &self.info.helper_name;
        let grpc = |s: tonic::Status| self.status_error("QueryPathInfo", &s);
        let mut entries = Vec::with_capacity(store_paths.len());
        for store_paths in pack(store_paths, self.info.max_frame_bytes, |p| path_len(p)) {
            // an entry per path asked about, so a helper cannot grow the reply
            let mut left = store_paths.len();
            let mut stub = self.stub.clone();
            self.rt.block_on(async {
                let req = QueryPathInfoRequest { store_paths };
                let mut stream = stub.query_path_info(req).await.map_err(grpc)?.into_inner();
                while let Some(entry) = stream.message().await.map_err(grpc)? {
                    let Some(n) = left.checked_sub(1) else {
                        return Err(Error::Protocol(format!(
                            "store helper '{name}' sent more PathInfoEntry items than paths asked about"
                        )));
                    };
                    left = n;
                    entries.push(entry);
                }
                Ok(())
            })?;
        }
        Ok(entries)
    }

    /// Uploads derivations, local sources, or closure objects via native gRPC
    /// client streaming.
    pub fn upload_objects(&mut self, objects: &[&Object]) -> Result<u64> {
        if objects.is_empty() {
            return Ok(0);
        }
        let frame = self.info.max_frame_bytes;
        let max_chunk = frame.saturating_sub(1024).clamp(1024, STREAM_CHUNK_BYTES);
        let allow_handoff = self.info.has(Capability::LocalPathHandoff);

        let mut items = Vec::with_capacity(objects.len());
        for obj in objects {
            let (start, body) = build_upload_item(obj, allow_handoff, frame)?;
            // checked before the stream starts, so the helper gets no part of an
            // upload it cannot take
            let len = start_len(&start, None);
            if len > frame {
                return Err(Error::Protocol(format!(
                    "'{}' needs a {len}-byte UploadItemStart, above the {frame}-byte message size \
                     store helper '{}' negotiated",
                    start.store_path, self.info.helper_name
                )));
            }
            items.push((start, body));
        }

        let (tx, rx) = mpsc::channel::<UploadChunk>(UPLOAD_CHANNEL_DEPTH);
        let mut stub = self.stub.clone();
        let rpc_handle = self
            .rt
            .spawn(async move { stub.upload_objects(ReceiverStream::new(rx)).await });

        let mut total_sent = 0u64;
        let mut send_err: Option<Error> = None;
        for ((mut start, body), &obj) in items.into_iter().zip(objects.iter()) {
            // cloned here, not up front, so only the channel's few items are in memory
            if let (Body::Inline, Object::Drv { aterm, .. }) = (&body, obj) {
                start.payload = Some(upload_item_start::Payload::InlinePayload(aterm.to_vec()));
            }
            let inline_len = match &start.payload {
                Some(upload_item_start::Payload::InlinePayload(b)) => b.len() as u64,
                _ => 0,
            };
            if tx
                .blocking_send(UploadChunk {
                    part: Some(upload_chunk::Part::Start(start)),
                })
                .is_err()
            {
                send_err = Some(Error::Protocol(
                    "store helper closed UploadObjects stream early".into(),
                ));
                break;
            }
            total_sent = total_sent.saturating_add(inline_len);
            if matches!(body, Body::Streamed) {
                match stream_object_to_channel(obj, max_chunk, &tx) {
                    Ok(n) => total_sent = total_sent.saturating_add(n),
                    Err(e) => {
                        send_err = Some(e);
                        break;
                    }
                }
            }
        }
        if let Some(e) = send_err.take_if(|_| !tx.is_closed()) {
            // A local failure, such as a source whose NAR changed: reset the
            // stream, as a clean end would let the helper commit the item.
            rpc_handle.abort();
            let _ = self.rt.block_on(rpc_handle);
            return Err(e);
        }
        drop(tx);

        let reply = self.rt.block_on(rpc_handle).map_err(|e| {
            Error::Protocol(format!(
                "store helper '{}' UploadObjects task failed: {e}",
                self.info.helper_name
            ))
        })?;

        match (reply, send_err) {
            (Err(status), _) => Err(self.status_error("UploadObjects", &status)),
            (Ok(_), Some(e)) => Err(e),
            (Ok(resp), None) => {
                let reported = resp.into_inner().uploaded_bytes;
                Ok(if reported > 0 { reported } else { total_sent })
            }
        }
    }

    /// Submits a batch of derivations and streams build events until the
    /// helper finishes or `cancel_handle()` cancels it. The helper reads the
    /// derivations from its own store, which the upload filled first.
    pub fn build_batch(
        &mut self,
        jobs: &[Job],
        options: &Options,
        cb: &mut BuildCallbacks<'_>,
    ) -> Result<Built> {
        // a cancel() from here on, while the batch is packed too, stops this
        // build; one before it was for an earlier build
        self.cancel.cancelled.store(false, Ordering::Release);
        let name = &self.info.helper_name;
        if !self.info.has(Capability::Build) {
            return Err(Error::Usage(format!(
                "store helper '{name}' does not advertise BUILD capability"
            )));
        }
        let expected_targets: HashSet<String> = jobs.iter().map(|j| j.drv.to_string()).collect();
        let options = BuildOptions {
            build_timeout_secs: options.build_timeout,
            max_silent_time_secs: options.max_silent_time,
            cores: options.cores.min(u32::MAX as u64) as u32,
            max_jobs: options.max_jobs.min(u32::MAX as u64) as u32,
            keep_going: options.keep_going,
            fallback: options.try_fallback,
        };
        let mut req = vec![BuildBatchRequest {
            part: Some(build_batch_request::Part::Options(options)),
        }];
        req.extend(target_messages(jobs, self.info.max_frame_bytes));
        let mut stub = self.stub.clone();
        let this = &*self;
        let grpc = |s: tonic::Status| this.status_error("BuildBatch", &s);
        let (statuses, mut outputs, batch_ok) = this.rt.block_on(async {
            let mut stream = this
                .or_cancelled(async {
                    let req = tokio_stream::iter(req);
                    stub.build_batch(req).await.map_err(grpc)
                })
                .await?
                .into_inner();
            let mut statuses: HashMap<String, Status> = HashMap::new();
            let mut outputs: HashMap<String, BTreeMap<String, String>> = HashMap::new();
            // the stream must still end cleanly after Done: a later error status wins
            let mut done = None;
            loop {
                let next = this
                    .or_cancelled(async { stream.message().await.map_err(grpc) })
                    .await?;
                let Some(ev) = next else {
                    break;
                };
                if done.is_some() {
                    return Err(Error::Protocol(format!(
                        "store helper '{name}' sent a BuildEvent after BuildBatchDone"
                    )));
                }
                match ev.event {
                    Some(build_event::Event::Started(s)) => {
                        (cb.on_event)(Event::Started(Started {
                            drv_path: s.drv_path,
                        }));
                    }
                    Some(build_event::Event::Phase(p)) => {
                        (cb.on_event)(Event::Phase(Phase::remote(p.drv_path, &p.phase)));
                    }
                    Some(build_event::Event::LogLine(l)) => {
                        // a build's output may echo the URI as well
                        (cb.on_event)(Event::Log(Log {
                            drv_path: l.drv_path,
                            line: scrub_bytes(&this.cfg, l.line),
                        }));
                    }
                    Some(build_event::Event::Progress(p)) => {
                        (cb.on_progress)(p.done, p.expected, p.running, p.failed);
                    }
                    Some(build_event::Event::Output(o)) => {
                        StorePath::parse(&o.store_path)
                            .map_err(|e| Error::Protocol(e.to_string()))?;
                        outputs
                            .entry(o.drv_path)
                            .or_default()
                            .insert(o.output_name, o.store_path);
                    }
                    Some(build_event::Event::Status(s)) => {
                        // else its failure could stand for the batch's
                        if !expected_targets.contains(&s.drv_path) {
                            return Err(Error::Protocol(format!(
                                "store helper '{name}' sent BuildStatus for '{}', which the \
                                 batch did not ask for",
                                s.drv_path
                            )));
                        }
                        if statuses.contains_key(&s.drv_path) {
                            return Err(Error::Protocol(format!(
                                "store helper '{name}' sent duplicate BuildStatus for '{}'",
                                s.drv_path
                            )));
                        }
                        let status = if s.ok {
                            (cb.on_event)(Event::Stopped(Stopped {
                                drv_path: s.drv_path.clone(),
                                built: true,
                            }));
                            Status::ok()
                        } else {
                            // as a status error's message, it may echo the URI
                            let reason = scrub(&this.cfg, &s.reason);
                            (cb.on_event)(failed_event(&s.drv_path, &reason));
                            Status::failed(reason, if s.exit_code != 0 { s.exit_code } else { 1 })
                        };
                        statuses.insert(s.drv_path, status);
                    }
                    Some(build_event::Event::Done(d)) => done = Some(d.ok),
                    None => {
                        return Err(Error::Protocol(format!(
                            "store helper '{name}' sent empty BuildEvent"
                        )));
                    }
                }
            }
            let Some(batch_ok) = done else {
                return Err(Error::Protocol(format!(
                    "store helper '{name}' ended BuildBatch stream without BuildBatchDone"
                )));
            };
            Ok((statuses, outputs, batch_ok))
        })?;
        for target in &expected_targets {
            if !statuses.contains_key(target) {
                return Err(Error::Protocol(format!(
                    "store helper '{name}' omitted BuildStatus for target '{target}'"
                )));
            }
        }
        if !batch_ok && statuses.values().all(|s| s.ok) {
            return Err(Error::Store(format!(
                "store helper '{name}' reported BuildBatchDone(ok=false)"
            )));
        }
        outputs.retain(|drv, _| statuses.get(drv).is_some_and(|s| s.ok));
        Ok(Built { statuses, outputs })
    }

    /// `fut`, unless `cancel_handle()` cancels the build first.
    async fn or_cancelled<T>(&self, fut: impl Future<Output = Result<T>>) -> Result<T> {
        // enabled before the flag is read, so a cancel() in between still wakes it
        let notified = self.cancel.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let cancelled = || {
            self.status_error(
                "BuildBatch",
                &tonic::Status::cancelled("build cancelled by client"),
            )
        };
        if self.cancel.cancelled.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        tokio::select! {
            biased;
            () = notified => Err(cancelled()),
            r = fut => r,
        }
    }

    /// Streams raw NAR bytes for `paths` in strict request order (`0..N-1`),
    /// each checked against its `expected` size before it is passed on and
    /// against its hash once it ends.
    pub fn fetch_outputs_to_nar(
        &mut self,
        paths: &[StorePath],
        expected: &[ExpectedNar],
        sink: NarChunkSink<'_>,
    ) -> Result<()> {
        self.fetch_outputs(paths, expected, None, &mut |idx, step| match step {
            FetchStep::Chunk(bytes) => sink(idx, bytes).map_err(|e| Error::Protocol(e.to_string())),
            FetchStep::End | FetchStep::Materialized(_) => Ok(()),
        })
    }

    /// Fetches `paths` into `dir/<base_name>`, moving them in, all or none,
    /// once every request ended with `FetchDone(ok=true)`.
    ///
    /// Materialized handoff is confined to a private staging subdirectory inside
    /// `dir`, verified via canonical path containment, and re-dumped/restored
    /// through NAR so mode bits, symlinks, and exact `nar_hash`/`nar_size`
    /// always match Nix semantics. A streamed NAR is spooled beside `dir`.
    pub fn fetch_outputs_into_dir(
        &mut self,
        paths: &[StorePath],
        dir: &Path,
        expected: &[ExpectedNar],
    ) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let stage_dir = if self.info.has(Capability::MaterializedFetch) {
            let d = private_dir(".iets-fetch-stage-")
                .tempdir_in(dir)
                .map_err(|e| {
                    Error::io(
                        format!("cannot create staging directory in '{}'", dir.display()),
                        e,
                    )
                })?;
            let root = fs::canonicalize(d.path())
                .map_err(|e| Error::io("cannot canonicalize staging directory", e))?;
            // the helper gets it as text, so a path that is not UTF-8 goes
            // unused and the NARs stream instead
            root.into_os_string()
                .into_string()
                .ok()
                .map(|root| (d, root))
        } else {
            None
        };
        let stage_root = stage_dir.as_ref().map(|(_, root)| root.as_str());
        let io_err = |e: io::Error| Error::Protocol(e.to_string());
        let mut spool: Option<File> = None;
        let mut staged = Vec::with_capacity(paths.len());
        let this = &*self;
        this.fetch_outputs(paths, expected, stage_root, &mut |idx, step| {
            let target = dir.join(paths[idx].base_name());
            match step {
                FetchStep::Chunk(bytes) => {
                    let file = match &mut spool {
                        Some(f) => f,
                        None => spool.insert(tempfile::tempfile_in(dir).map_err(io_err)?),
                    };
                    file.write_all(bytes).map_err(io_err)
                }
                FetchStep::End => {
                    let mut file = match spool.take() {
                        Some(f) => f,
                        None => tempfile::tempfile_in(dir).map_err(io_err)?,
                    };
                    file.rewind().map_err(io_err)?;
                    staged.push(Staged::new(&target, |dst| {
                        restore_path(&mut BufReader::new(file), dst).map_err(io_err)
                    })?);
                    Ok(())
                }
                FetchStep::Materialized(local) => {
                    let root = stage_root
                        .expect("FetchOutputs passes materialized paths only with a stage");
                    let src = verify_staged_path(
                        &this.info.helper_name,
                        Path::new(root),
                        Path::new(local),
                    )?;
                    staged.push(Staged::new(&target, |dst| {
                        canonicalize_staged_into(&src, dst, &paths[idx], &expected[idx])
                            .map_err(|e| Error::Store(e.to_string()))
                    })?);
                    Ok(())
                }
            }
        })?;
        publish(staged)
    }

    /// Fetches `paths` in order, in as many `FetchOutputs` requests as the
    /// negotiated message size needs, and hands each step to `on` with its
    /// index in `paths`. `stage` is the materialized-fetch staging directory,
    /// if any, offered with every path that fits a request beside it.
    fn fetch_outputs(
        &self,
        paths: &[StorePath],
        expected: &[ExpectedNar],
        stage: Option<&str>,
        on: &mut dyn FnMut(usize, FetchStep<'_>) -> Result<()>,
    ) -> Result<()> {
        if expected.len() != paths.len() {
            return Err(Error::Store("expected NAR metadata length mismatch".into()));
        }
        // what the other fields cost at most: `allow_materialized`, and `dest_dir`
        let budget =
            (self.info.max_frame_bytes - 2).saturating_sub(path_len(stage.unwrap_or_default()));
        let names = paths.iter().map(StorePath::to_string);
        let mut first = 0;
        for store_paths in pack(names, budget, |p| path_len(p)) {
            let end = first + store_paths.len();
            // a path with no room beside `dest_dir` streams instead
            let fits = store_paths.iter().map(|p| path_len(p)).sum::<usize>() <= budget;
            let stage = stage.filter(|_| fits);
            let req = FetchOutputsRequest {
                store_paths,
                allow_materialized: stage.is_some(),
                dest_dir: stage.unwrap_or_default().to_string(),
            };
            self.fetch_request(
                req,
                &paths[first..end],
                &expected[first..end],
                &mut |i, step| on(first + i, step),
            )?;
            first = end;
        }
        Ok(())
    }

    /// Drives one `FetchOutputs` stream for `paths`, the ones `req` names:
    /// checks that each path's bytes come in order, within and matching its
    /// `expected` NAR, then hands each step to `on`.
    fn fetch_request(
        &self,
        req: FetchOutputsRequest,
        paths: &[StorePath],
        expected: &[ExpectedNar],
        on: &mut dyn FnMut(usize, FetchStep<'_>) -> Result<()>,
    ) -> Result<()> {
        let name = &self.info.helper_name;
        let materialized = req.allow_materialized;
        let out_of_order = |what: &str, idx: usize, next: usize| {
            Error::Protocol(format!(
                "store helper '{name}' sent out-of-order {what} for index {idx} (expected {next})"
            ))
        };
        let mut stub = self.stub.clone();
        let n = paths.len();
        let mut next = 0usize;
        // the hash of the NAR in progress, and its byte count
        let mut nar: Option<Hasher> = None;
        let grpc = |s: tonic::Status| self.status_error("FetchOutputs", &s);
        let done = self.rt.block_on(async {
            let mut stream = stub.fetch_outputs(req).await.map_err(grpc)?.into_inner();
            // the stream must still end cleanly after Done: a later error status wins
            let mut done = None;
            while let Some(ev) = stream.message().await.map_err(grpc)? {
                if done.is_some() {
                    return Err(Error::Protocol(format!(
                        "store helper '{name}' sent a FetchOutputsEvent after FetchDone"
                    )));
                }
                match ev.event {
                    Some(fetch_outputs_event::Event::Chunk(c)) => {
                        let idx = c.path_index as usize;
                        if idx >= n || idx != next {
                            return Err(out_of_order("fetch chunk", idx, next));
                        }
                        let h = nar.get_or_insert_with(|| Hasher::new(HashAlgo::Sha256));
                        if !c.nar_chunk.is_empty() {
                            let limit = expected[idx].nar_size;
                            if h.bytes_written() + c.nar_chunk.len() as u64 > limit {
                                return Err(Error::Store(format!(
                                    "NAR stream for '{}' exceeded its expected {limit} bytes",
                                    paths[idx]
                                )));
                            }
                            h.update(&c.nar_chunk);
                            on(idx, FetchStep::Chunk(&c.nar_chunk))?;
                        }
                        if c.eof {
                            let h = nar.take().expect("set above");
                            let size = h.bytes_written();
                            verify_nar_digest(&paths[idx], &expected[idx], h.finish(), size)?;
                            on(idx, FetchStep::End)?;
                            next += 1;
                        }
                    }
                    Some(fetch_outputs_event::Event::Materialized(m)) => {
                        if !materialized {
                            return Err(Error::Protocol(format!(
                                "store helper '{name}' sent FetchMaterialized when allow_materialized=false"
                            )));
                        }
                        let idx = m.path_index as usize;
                        if idx >= n || idx != next || nar.is_some() {
                            return Err(out_of_order("FetchMaterialized", idx, next));
                        }
                        on(idx, FetchStep::Materialized(&m.local_path))?;
                        next += 1;
                    }
                    Some(fetch_outputs_event::Event::Done(d)) => done = Some(d.ok),
                    None => {
                        return Err(Error::Protocol(format!(
                            "store helper '{name}' sent empty FetchOutputsEvent"
                        )));
                    }
                }
            }
            Ok(done)
        })?;
        if done != Some(true) || next != n {
            return Err(Error::Protocol(format!(
                "store helper '{name}' ended FetchOutputs incomplete (completed {next}/{n}, done={}, ok={})",
                done.is_some(),
                done == Some(true)
            )));
        }
        Ok(())
    }

    /// Streams build log bytes for a derivation or output path, the store URI
    /// redacted. Returns `Ok(false)` if the helper lacks `LOG` or reports `NotFound`.
    pub fn get_build_log(
        &mut self,
        path: &str,
        on_chunk: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<bool> {
        if !self.info.has(Capability::Log) {
            return Ok(false);
        }
        let req = GetBuildLogRequest {
            path: path.to_string(),
        };
        let mut stub = self.stub.clone();

        let mut scrubber = Scrubber::new(&self.cfg);
        let mut emit = |bytes: Vec<u8>| {
            if bytes.is_empty() {
                return Ok(());
            }
            on_chunk(&bytes).map_err(|e| tonic::Status::internal(e.to_string()))
        };
        let res: result::Result<bool, tonic::Status> = self.rt.block_on(async {
            // NotFound is "no log" until the first byte, whether it comes as
            // the reply or as the status that ends an empty stream
            let mut sent = false;
            let not_found = |s: tonic::Status, sent: bool| match s.code() {
                tonic::Code::NotFound if !sent => Ok(false),
                _ => Err(s),
            };
            let mut stream = match stub.get_build_log(req).await {
                Ok(resp) => resp.into_inner(),
                Err(s) => return not_found(s, sent),
            };
            loop {
                match stream.message().await {
                    Ok(Some(chunk)) if chunk.data.is_empty() => {}
                    Ok(Some(chunk)) => {
                        sent = true;
                        emit(scrubber.feed(&chunk.data))?;
                    }
                    Ok(None) => {
                        emit(scrubber.finish())?;
                        return Ok(true);
                    }
                    Err(s) => return not_found(s, sent),
                }
            }
        });

        res.map_err(|s| self.status_error("GetBuildLog", &s))
    }

    /// Requests graceful shutdown with a short bounded deadline, then reaps the child.
    pub fn shutdown(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let mut stub = self.stub.clone();
        let _ = self.rt.block_on(async {
            tokio::time::timeout(SHUTDOWN_RPC_TIMEOUT, stub.shutdown(ShutdownRequest {})).await
        });
        reap_child(&mut self.child);
    }

    fn status_error(&self, op: &str, s: &tonic::Status) -> Error {
        // after a transport failure the helper may have crashed mid-write
        let settle = matches!(
            s.code(),
            tonic::Code::Unavailable | tonic::Code::Unknown | tonic::Code::Internal
        );
        let msg = format!(
            "store helper '{}' {op} failed ({:?}): {}{}",
            self.info.helper_name,
            s.code(),
            scrub(&self.cfg, s.message()),
            stderr_suffix(&self.stderr, settle)
        );
        match s.code() {
            tonic::Code::InvalidArgument
            | tonic::Code::Unimplemented
            | tonic::Code::PermissionDenied
            | tonic::Code::Unauthenticated => Error::Usage(msg),
            tonic::Code::OutOfRange | tonic::Code::Unavailable | tonic::Code::Internal => {
                Error::Protocol(msg)
            }
            _ => Error::Store(msg),
        }
    }
}

impl Drop for ExternalClient {
    /// The bounded Shutdown first: a helper exits on it, instead of being
    /// killed after the grace period.
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(unix)]
#[derive(Clone)]
struct UnixConnector(PathBuf);

#[cfg(unix)]
impl tonic::codegen::Service<Uri> for UnixConnector {
    type Response = hyper_util::rt::TokioIo<tokio::net::UnixStream>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = result::Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<result::Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _uri: Uri) -> Self::Future {
        let path = self.0.clone();
        Box::pin(async move {
            let stream = tokio::net::UnixStream::connect(path).await?;
            Ok(hyper_util::rt::TokioIo::new(stream))
        })
    }
}

#[cfg(unix)]
async fn connect_unix(path: PathBuf) -> result::Result<Channel, tonic::transport::Error> {
    Endpoint::from_static("http://[::]:50051")
        .connect_timeout(STARTUP_TIMEOUT)
        .initial_stream_window_size(8 << 20)
        .initial_connection_window_size(32 << 20)
        .connect_with_connector(UnixConnector(path))
        .await
}

fn read_handshake_line(
    stdout: ChildStdout,
    helper_name: &str,
    stderr_buf: &StderrTail,
) -> Result<String> {
    let (tx, rx) = std_mpsc::sync_channel::<io::Result<String>>(1);
    let _ = thread::Builder::new()
        .name("iets-helper-handshake".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::with_capacity(128);
            let res = match (&mut reader)
                .take(MAX_HANDSHAKE_LINE_BYTES as u64 + 1)
                .read_until(b'\n', &mut buf)
            {
                Err(e) => Err(e),
                Ok(_) if buf.last() == Some(&b'\n') => {
                    buf.pop();
                    String::from_utf8(buf)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
                }
                Ok(_) if buf.len() > MAX_HANDSHAKE_LINE_BYTES => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "helper readiness banner exceeded 4 KiB",
                )),
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "helper closed stdout before readiness banner",
                )),
            };
            let ok = res.is_ok();
            let _ = tx.send(res);
            if ok {
                let _ = io::copy(&mut reader, &mut io::sink());
            }
        });

    let line = match rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(line)) => line,
        Ok(Err(e)) => {
            return Err(with_stderr(
                format!("store helper '{helper_name}' startup failed: {e}"),
                stderr_buf,
            ));
        }
        Err(_) => {
            return Err(with_stderr(
                format!("store helper '{helper_name}' timed out waiting for readiness banner"),
                stderr_buf,
            ));
        }
    };

    let trimmed = line.trim_end_matches('\r');
    let Some(endpoint) = trimmed.strip_prefix(HANDSHAKE_PREFIX) else {
        return Err(with_stderr(
            format!(
                "store helper '{helper_name}' emitted invalid readiness banner (expected prefix '{HANDSHAKE_PREFIX}')"
            ),
            stderr_buf,
        ));
    };
    Ok(endpoint.to_string())
}

/// A startup failure, usually the helper's exit, so its stderr may still be
/// arriving.
fn with_stderr(msg: String, stderr: &StderrTail) -> Error {
    Error::Protocol(format!("{msg}{}", stderr_suffix(stderr, true)))
}

/// `text` without the configured URI, which a helper may echo with its
/// credentials in it.
fn scrub(cfg: &ExternalConfig, text: &str) -> String {
    if cfg.url.is_empty() {
        return text.to_string();
    }
    text.replace(&cfg.url, &cfg.redacted_url())
}

/// `bytes` without the configured URI, as `scrub`, every other byte left as
/// it was.
fn scrub_bytes(cfg: &ExternalConfig, bytes: Vec<u8>) -> Vec<u8> {
    if memmem::find(&bytes, cfg.url.as_bytes()).is_none() {
        return bytes;
    }
    let mut s = Scrubber::new(cfg);
    let mut out = s.feed(&bytes);
    out.append(&mut s.finish());
    out
}

/// `scrub_bytes` over a stream of chunks, which a URI may span: only the
/// bytes it may have started in wait for the next chunk.
struct Scrubber<'a> {
    url: &'a [u8],
    redacted: String,
    held: Vec<u8>,
}

impl<'a> Scrubber<'a> {
    fn new(cfg: &'a ExternalConfig) -> Self {
        Scrubber {
            url: cfg.url.as_bytes(),
            redacted: cfg.redacted_url(),
            held: Vec::new(),
        }
    }

    /// What of the stream, `chunk` included, no later chunk can change.
    fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(chunk);
        let Some(tail) = self.url.len().checked_sub(1) else {
            return mem::take(&mut self.held);
        };
        let mut out = Vec::with_capacity(self.held.len());
        let mut rest = 0;
        for at in memmem::find_iter(&self.held, self.url) {
            out.extend_from_slice(&self.held[rest..at]);
            out.extend_from_slice(self.redacted.as_bytes());
            rest = at + self.url.len();
        }
        let from = self.held.len().saturating_sub(tail).max(rest);
        let end = (from..self.held.len())
            .find(|&at| self.url.starts_with(&self.held[at..]))
            .unwrap_or(self.held.len());
        out.extend_from_slice(&self.held[rest..end]);
        self.held.drain(..end);
        out
    }

    /// The bytes still held, once the stream ended.
    fn finish(self) -> Vec<u8> {
        self.held
    }
}

/// The helper's captured stderr, as a suffix for an error message.
fn stderr_suffix(stderr: &StderrTail, settle: bool) -> String {
    let tail = stderr.snapshot(settle);
    if tail.is_empty() {
        String::new()
    } else {
        format!("\nhelper stderr:\n{tail}")
    }
}

fn build_hello_options(options: &Options) -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert(
        "build-timeout".to_string(),
        options.build_timeout.to_string(),
    );
    map.insert(
        "max-silent-time".to_string(),
        options.max_silent_time.to_string(),
    );
    map.insert("fallback".to_string(), options.try_fallback.to_string());
    map.insert("keep-going".to_string(), options.keep_going.to_string());
    if options.cores > 0 {
        map.insert("cores".to_string(), options.cores.to_string());
    }
    if options.max_jobs > 0 {
        map.insert("max-jobs".to_string(), options.max_jobs.to_string());
    }
    for (k, v) in &options.overrides {
        if ALLOWED_HELLO_OPTIONS.contains(&k.as_str()) {
            map.insert(k.clone(), v.clone());
        }
    }
    map
}

fn apply_hello(info: &mut HelperInfo, hello: HelloResponse) -> Result<()> {
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(Error::Protocol(format!(
            "store helper '{}' speaks protocol version {}, expected {PROTOCOL_VERSION}",
            info.helper_name, hello.protocol_version
        )));
    }
    info.helper_version = hello.helper_version;
    info.capabilities = hello
        .capabilities
        .into_iter()
        .filter_map(|raw| Capability::try_from(raw).ok())
        .filter(|c| *c != Capability::Unspecified)
        .collect();
    if hello.max_frame_bytes > 0 {
        let negotiated = (hello.max_frame_bytes as usize).min(DEFAULT_MAX_FRAME_BYTES);
        if negotiated < MIN_FRAME_BYTES {
            return Err(Error::Protocol(format!(
                "store helper '{}' negotiated max_frame_bytes={negotiated} below minimum {MIN_FRAME_BYTES}",
                info.helper_name
            )));
        }
        info.max_frame_bytes = negotiated;
    }
    info.trusted = hello.trusted;
    Ok(())
}

/// `jobs` as `BuildBatch` messages of at most `frame` bytes each, packed
/// with as many targets as fit. A job whose outputs alone overflow one
/// message is split across several under its `drv_path`.
fn target_messages(jobs: &[Job], frame: usize) -> Vec<BuildBatchRequest> {
    // what wrapping the targets costs: a tag and a length of at most `frame`
    let budget = frame - 1 - length_delimiter_len(frame);
    let pieces = jobs.iter().flat_map(|j| target_pieces(j, budget));
    (pack(pieces, budget, entry_len).into_iter())
        .map(|targets| BuildBatchRequest {
            part: Some(build_batch_request::Part::Targets(BuildTargets { targets })),
        })
        .collect()
}

/// `items` in runs of at most `budget` bytes, each item `len` of them, so
/// each run fits one message. An item above `budget` gets a run of its own.
fn pack<T>(
    items: impl IntoIterator<Item = T>,
    budget: usize,
    len: impl Fn(&T) -> usize,
) -> Vec<Vec<T>> {
    let mut runs = Vec::new();
    let (mut run, mut used) = (Vec::new(), 0);
    for item in items {
        let n = len(&item);
        if used + n > budget && !run.is_empty() {
            runs.push(mem::take(&mut run));
            used = 0;
        }
        used += n;
        run.push(item);
    }
    if !run.is_empty() {
        runs.push(run);
    }
    runs
}

/// `job` as one target, or as several of at most `budget` bytes each.
fn target_pieces(job: &Job, budget: usize) -> Vec<BuildTarget> {
    let drv_path = job.drv.to_string();
    let empty = || BuildTarget {
        drv_path: drv_path.clone(),
        outputs: Vec::new(),
    };
    let (mut pieces, mut cur) = (Vec::new(), empty());
    for out in &job.outputs {
        cur.outputs.push(out.clone());
        if cur.outputs.len() > 1 && entry_len(&cur) > budget {
            let outputs = cur.outputs.split_off(cur.outputs.len() - 1);
            pieces.push(mem::replace(&mut cur, BuildTarget { outputs, ..empty() }));
        }
    }
    pieces.push(cur);
    pieces
}

/// What `p` adds to a field of paths: its tag, its length and itself.
fn path_len(p: &str) -> usize {
    1 + length_delimiter_len(p.len()) + p.len()
}

/// What `t` adds to `BuildTargets`: its tag, its length and itself.
fn entry_len(t: &BuildTarget) -> usize {
    let len = t.encoded_len();
    1 + length_delimiter_len(len) + len
}

/// The size of the `UploadChunk` carrying `start`, with `inline` more bytes
/// of payload in it.
fn start_len(start: &UploadItemStart, inline: Option<usize>) -> usize {
    let len = start.encoded_len() + inline.map_or(0, |n| 1 + length_delimiter_len(n) + n);
    1 + length_delimiter_len(len) + len
}

/// How an upload item's bytes follow its `UploadItemStart`.
enum Body {
    /// In the start message itself, filled in just before it is sent.
    Inline,
    /// Named by `UploadItemStart.payload`: a local path the helper reads.
    Handoff,
    /// As `UploadChunk::Data` messages after the start.
    Streamed,
}

/// `obj`'s upload header, and how its bytes follow: a `.drv` inline when
/// its ATerm fits one `frame`-byte message beside the header, a source by
/// its local path when that fits.
fn build_upload_item(
    obj: &Object,
    allow_handoff: bool,
    frame: usize,
) -> Result<(UploadItemStart, Body)> {
    match obj {
        Object::Drv {
            path,
            aterm,
            references,
            hashes,
        } => {
            let h = hashes.get_or_init(|| DrvHashes::of(aterm));
            let start = UploadItemStart {
                store_path: path.to_string(),
                kind: UploadKind::Drv as i32,
                nar_hash: h.nar_hash.bytes().to_vec(),
                nar_size: h.nar_size,
                references: references.iter().map(StorePath::to_string).collect(),
                ca: format!("text:sha256:{}", h.text.to_nix32()),
                ..UploadItemStart::default()
            };
            let fits = start_len(&start, Some(aterm.len())) <= frame;
            let body = if aterm.len() <= INLINE_THRESHOLD_BYTES && fits {
                Body::Inline
            } else {
                Body::Streamed
            };
            Ok((start, body))
        }
        Object::Source {
            path,
            at,
            kind,
            nar_hash,
            nar_size,
        } => {
            let (ca, references) =
                source_ca(at, kind, nar_hash).map_err(|e| Error::io("hashing text source", e))?;
            let handoff = match (&at.src, at.local()) {
                (Src::Fs { accepted: None, .. }, Some(local)) if allow_handoff => {
                    local.to_str().map(str::to_string)
                }
                _ => None,
            };
            let mut start = UploadItemStart {
                store_path: path.to_string(),
                kind: UploadKind::Source as i32,
                nar_hash: nar_hash.bytes().to_vec(),
                nar_size: *nar_size,
                references: references.iter().map(StorePath::to_string).collect(),
                ca,
                payload: handoff.map(upload_item_start::Payload::LocalPath),
                ..UploadItemStart::default()
            };
            // a local path too long for the header's message streams instead
            if start.payload.is_some() && start_len(&start, None) > frame {
                start.payload = None;
            }
            let body = if start.payload.is_some() {
                Body::Handoff
            } else {
                Body::Streamed
            };
            Ok((start, body))
        }
        Object::Closure { fetched, .. } => {
            let i = &fetched.info;
            Ok((
                UploadItemStart {
                    store_path: i.path.to_string(),
                    kind: UploadKind::ClosurePath as i32,
                    nar_hash: i.nar_hash.bytes().to_vec(),
                    nar_size: i.nar_size,
                    references: i
                        .all_references()
                        .iter()
                        .map(StorePath::to_string)
                        .collect(),
                    deriver: i
                        .deriver
                        .as_ref()
                        .map(StorePath::to_string)
                        .unwrap_or_default(),
                    sigs: i.sigs.clone(),
                    ca: i.ca.clone().unwrap_or_default(),
                    payload: None,
                },
                Body::Streamed,
            ))
        }
    }
}

fn stream_object_to_channel(
    obj: &Object,
    max_chunk: usize,
    tx: &mpsc::Sender<UploadChunk>,
) -> Result<u64> {
    let mut sink = ChannelChunkSink {
        tx,
        buf: Vec::with_capacity(max_chunk),
        max_chunk,
        total: 0,
    };
    match obj {
        Object::Drv { aterm, .. } => {
            sink.write_all(aterm)
                .map_err(|e| Error::Protocol(format!("UploadObjects stream write failed: {e}")))?;
        }
        Object::Source {
            path,
            at,
            nar_hash,
            nar_size,
            ..
        } => {
            let expected = ExpectedNar {
                nar_hash: *nar_hash,
                nar_size: *nar_size,
            };
            let mut tee = HashingWriter::new(&mut sink, *nar_size);
            at.nar(&mut tee)
                .map_err(|e| Error::io(format!("dumping source '{path}'"), e))?;
            let (got, total) = tee.finish();
            verify_nar_digest(path, &expected, got, total)?;
        }
        Object::Closure { fetched, nar } => {
            let info = &fetched.info;
            let expected = ExpectedNar {
                nar_hash: info.nar_hash,
                nar_size: info.nar_size,
            };
            let method = Compression::nar_method(&info.compression)
                .map_err(|e| Error::io("opening closure NAR", e))?;
            let file = File::open(&**nar).map_err(|e| Error::io("opening closure file", e))?;
            let mut reader = method
                .reader(Box::new(file))
                .map_err(|e| Error::io("decompressing closure NAR", e))?;
            let mut tee = HashingWriter::new(&mut sink, info.nar_size);
            io::copy(&mut reader, &mut tee).map_err(|e| Error::io("streaming closure NAR", e))?;
            let (got, total) = tee.finish();
            verify_nar_digest(&info.path, &expected, got, total)?;
        }
    }
    sink.finish()?;
    Ok(sink.total)
}

/// Single-pass SHA-256 hashing writer that refuses to write past `max_bytes`.
struct HashingWriter<W> {
    inner: W,
    hasher: Hasher,
    max_bytes: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W, max_bytes: u64) -> Self {
        Self {
            inner,
            hasher: Hasher::new(HashAlgo::Sha256),
            max_bytes,
        }
    }

    fn finish(mut self) -> (Hash, u64) {
        let _ = self.inner.flush();
        let total = self.hasher.bytes_written();
        (self.hasher.finish(), total)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let limit = self.max_bytes;
        if self.hasher.bytes_written() + buf.len() as u64 > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("NAR stream exceeded expected limit of {limit} bytes"),
            ));
        }
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct ChannelChunkSink<'a> {
    tx: &'a mpsc::Sender<UploadChunk>,
    buf: Vec<u8>,
    max_chunk: usize,
    total: u64,
}

impl ChannelChunkSink<'_> {
    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = mem::replace(&mut self.buf, Vec::with_capacity(self.max_chunk));
        self.tx
            .blocking_send(UploadChunk {
                part: Some(upload_chunk::Part::Data(chunk)),
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "UploadObjects stream closed"))
    }

    fn finish(&mut self) -> Result<()> {
        self.flush_chunk()
            .map_err(|e| Error::Protocol(format!("UploadObjects stream flush failed: {e}")))
    }
}

impl Write for ChannelChunkSink<'_> {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let len = data.len();
        self.total = self.total.saturating_add(len as u64);
        while !data.is_empty() {
            let avail = self.max_chunk - self.buf.len();
            let take = avail.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == self.max_chunk {
                self.flush_chunk()?;
            }
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()
    }
}

fn verify_nar_digest(
    path: &StorePath,
    expected: &ExpectedNar,
    actual: Hash,
    actual_size: u64,
) -> Result<()> {
    if actual_size != expected.nar_size {
        return Err(Error::Store(format!(
            "NAR size mismatch for '{path}': got {actual_size} bytes, expected {}",
            expected.nar_size
        )));
    }
    if actual != expected.nar_hash {
        return Err(Error::Store(format!(
            "NAR hash mismatch for '{path}': got {}, expected {}",
            actual.to_sri(),
            expected.nar_hash.to_sri()
        )));
    }
    Ok(())
}

/// Requires `candidate` to be a direct child of the canonical `stage_root` so no
/// intermediate directory component can be swapped out between check and dump.
fn verify_staged_path(helper_name: &str, stage_root: &Path, candidate: &Path) -> Result<PathBuf> {
    let Some(parent) = candidate.parent() else {
        return Err(Error::Protocol(format!(
            "store helper '{helper_name}' returned invalid materialized path '{}'",
            candidate.display()
        )));
    };
    let canon_parent = fs::canonicalize(parent).map_err(|e| {
        Error::Protocol(format!(
            "store helper '{helper_name}' materialized path '{}' cannot be resolved: {e}",
            candidate.display()
        ))
    })?;
    if canon_parent != stage_root {
        return Err(Error::Protocol(format!(
            "store helper '{helper_name}' materialized path '{}' escapes staging directory",
            candidate.display()
        )));
    }
    let Some(name) = candidate.file_name() else {
        return Err(Error::Protocol(format!(
            "store helper '{helper_name}' materialized path '{}' has no file name",
            candidate.display()
        )));
    };
    let staged = stage_root.join(name);
    fs::symlink_metadata(&staged).map_err(|e| {
        Error::Protocol(format!(
            "store helper '{helper_name}' materialized path '{}' missing: {e}",
            staged.display()
        ))
    })?;
    Ok(staged)
}

fn canonicalize_staged_into(
    src: &Path,
    dst: &Path,
    store_path: &StorePath,
    expected: &ExpectedNar,
) -> Result<()> {
    let mut tmp = tempfile::tempfile().map_err(|e| Error::io("cannot create temp NAR file", e))?;
    let (got, total) = {
        let mut tee = HashingWriter::new(BufWriter::new(&mut tmp), expected.nar_size);
        let mut keep_all = |_: &Path, _: FileType| true;
        dump_path(src, &mut tee, &mut keep_all)?;
        tee.finish()
    };
    verify_nar_digest(store_path, expected, got, total)?;
    // the snapshot is what gets restored, so the staged tree can go first
    let _ = remove_any(src);
    tmp.rewind()
        .map_err(|e| Error::io("cannot rewind temp NAR file", e))?;
    restore_path(&mut BufReader::new(tmp), dst)
        .map_err(|e| Error::io(format!("cannot restore '{}'", dst.display()), e))
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn child_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child guard still armed")
    }

    fn disarm(mut self) -> Child {
        self.0.take().expect("child guard still armed")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            reap_child(&mut child);
        }
    }
}

#[cfg(unix)]
fn create_unix_socket_path() -> Result<(TempDir, PathBuf)> {
    const MAX_SUN_PATH: usize = 100;
    let try_dir = |base: Option<&Path>| -> io::Result<(TempDir, PathBuf)> {
        let dir = match base {
            Some(p) => private_dir("iets-h-").tempdir_in(p)?,
            None => private_dir("iets-h-").tempdir()?,
        };
        let sock = dir.path().join("h.sock");
        Ok((dir, sock))
    };
    let (dir, sock) =
        try_dir(None).map_err(|e| Error::io("cannot create helper socket directory", e))?;
    if sock.as_os_str().len() < MAX_SUN_PATH {
        return Ok((dir, sock));
    }
    drop(dir);
    let (dir, sock) = try_dir(Some(Path::new("/tmp")))
        .map_err(|e| Error::io("cannot create helper socket directory in /tmp", e))?;
    if sock.as_os_str().len() >= MAX_SUN_PATH {
        return Err(Error::Protocol(format!(
            "helper Unix socket path '{}' exceeds {MAX_SUN_PATH} bytes",
            sock.display()
        )));
    }
    Ok((dir, sock))
}

/// A builder of temporary directories only their owner can enter, which
/// `tempfile` otherwise leaves to the umask.
fn private_dir(prefix: &str) -> tempfile::Builder<'_, 'static> {
    let mut b = tempfile::Builder::new();
    b.prefix(prefix);
    #[cfg(unix)]
    b.permissions(fs::Permissions::from_mode(0o700));
    b
}

/// The replacement for `target`, built beside it and not yet in place:
/// dropped unpublished, it leaves whatever `target` held.
struct Staged {
    target: PathBuf,
    tmp: TempDir,
}

impl Staged {
    /// Builds the replacement for `target` beside it with `make`.
    fn new(target: &Path, make: impl FnOnce(&Path) -> Result<()>) -> Result<Staged> {
        let dir = target.parent().unwrap_or(Path::new("."));
        let tmp = private_dir(".iets-fetch-").tempdir_in(dir).map_err(|e| {
            Error::io(
                format!("cannot create a temporary directory in '{}'", dir.display()),
                e,
            )
        })?;
        make(&tmp.path().join("out"))?;
        Ok(Staged {
            target: target.to_owned(),
            tmp,
        })
    }

    /// Swaps the replacement in. The old entry waits in `tmp` for `put_back`,
    /// and goes with it.
    fn swap_in(&self) -> Result<()> {
        let _ = fs::rename(&self.target, self.tmp.path().join("old"));
        fs::rename(self.tmp.path().join("out"), &self.target).map_err(|e| {
            Error::io(
                format!(
                    "cannot move the fetched path to '{}'",
                    self.target.display()
                ),
                e,
            )
        })
    }

    /// Undoes `swap_in`, as `put_back`.
    fn swap_out(&mut self) -> Option<String> {
        let _ = fs::rename(&self.target, self.tmp.path().join("out"));
        self.put_back()
    }

    /// Moves back the old entry `swap_in` set aside, if any. One that cannot
    /// go back outlives `tmp`, and the result says where it is.
    fn put_back(&mut self) -> Option<String> {
        let old = self.tmp.path().join("old");
        if fs::symlink_metadata(&old).is_err() || fs::rename(&old, &self.target).is_ok() {
            return None;
        }
        self.tmp.disable_cleanup(true);
        Some(format!(
            "what '{}' held could not be put back, and is kept at '{}'",
            self.target.display(),
            old.display()
        ))
    }
}

/// Swaps every replacement in, or, when one fails, none. An old entry that
/// cannot be put back is kept, and the error's hint says where.
fn publish(mut staged: Vec<Staged>) -> Result<()> {
    for i in 0..staged.len() {
        if let Err(e) = staged[i].swap_in() {
            let (done, failed) = staged.split_at_mut(i);
            let kept: Vec<String> = (failed[0].put_back().into_iter())
                .chain(done.iter_mut().rev().filter_map(Staged::swap_out))
                .collect();
            return Err(if kept.is_empty() {
                e
            } else {
                Error::Hint(Box::new(e), kept.join("\n"))
            });
        }
    }
    Ok(())
}

fn remove_any(p: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(p)?;
    if meta.file_type().is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}

fn reap_child(child: &mut Child) {
    let deadline = Instant::now() + SHUTDOWN_EXIT_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

/// The last `MAX_STDERR_BYTES` of the helper's stderr, its URI scrubbed,
/// and whether the reader saw its end.
#[derive(Default)]
struct StderrTail {
    state: Mutex<(VecDeque<u8>, bool)>,
    changed: Condvar,
}

impl StderrTail {
    fn push(&self, bytes: &[u8]) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.0.extend(bytes);
        let excess = st.0.len().saturating_sub(MAX_STDERR_BYTES);
        st.0.drain(..excess);
        self.changed.notify_all();
    }

    fn end(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        self.changed.notify_all();
    }

    /// The tail as trimmed lossy UTF-8; with `settle`, once the stream ended
    /// or `STDERR_SETTLE` passed, whichever is first.
    fn snapshot(&self, settle: bool) -> String {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if settle {
            st = self
                .changed
                .wait_timeout_while(st, STDERR_SETTLE, |st| !st.1)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        String::from_utf8_lossy(st.0.make_contiguous())
            .trim()
            .to_string()
    }
}

/// Copies the helper's stderr into `sink`, scrubbed first: the tail drops
/// its oldest bytes, which could leave a part of the URI no scrub matches.
fn drain_stderr(mut stderr: impl Read, sink: &StderrTail, cfg: &ExternalConfig) {
    let mut scrubber = Scrubber::new(cfg);
    let mut buf = [0u8; 4096];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => sink.push(&scrubber.feed(&buf[..n])),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    sink.push(&scrubber.finish());
    sink.end();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A config whose URI holds a credential.
    fn cfg() -> ExternalConfig {
        ExternalConfig {
            url: "mock://h?token=s".into(),
            scheme: "mock".into(),
            helper: PathBuf::new(),
            system: String::new(),
        }
    }

    /// On Unix the socket's directory is all that keeps other users from the
    /// helper, as its RPCs carry no token there.
    #[cfg(unix)]
    #[test]
    fn the_socket_directory_is_private() {
        let (dir, sock) = create_unix_socket_path().unwrap();
        assert_eq!(sock.parent(), Some(dir.path()));
        let mode = fs::metadata(dir.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    }

    /// A replacement that fails, or is never published, keeps the old
    /// entry, and one that is published swaps it out, each leaving nothing
    /// else behind.
    #[test]
    fn a_staged_replacement_keeps_or_swaps_the_old_entry() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("old"), b"old").unwrap();
        let write = |dst: &Path| fs::write(dst, b"new").map_err(|e| Error::io("writing", e));
        assert!(Staged::new(&target, |_| Err(Error::Store("no".into()))).is_err());
        drop(Staged::new(&target, write).unwrap());
        assert_eq!(fs::read(target.join("old")).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        publish(vec![Staged::new(&target, write).unwrap()]).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A replacement that cannot be moved in puts back the ones before it.
    #[test]
    fn a_failed_publish_puts_back_what_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let targets = ["a", "b", "c"].map(|n| dir.path().join(n));
        fs::write(&targets[0], b"old").unwrap();
        let write = |dst: &Path| fs::write(dst, b"new").map_err(|e| Error::io("writing", e));
        let staged: Vec<Staged> = (targets.iter())
            .map(|t| Staged::new(t, write).unwrap())
            .collect();
        fs::remove_file(staged[2].tmp.path().join("out")).unwrap();
        assert!(publish(staged).is_err());
        assert_eq!(fs::read(&targets[0]).unwrap(), b"old");
        assert!(!targets[1].exists() && !targets[2].exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// What a replacement swapped out that cannot go back outlives it, and
    /// the rollback says where it is.
    #[cfg(unix)]
    #[test]
    fn an_old_entry_that_cannot_go_back_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("old"), b"old").unwrap();
        let write = |dst: &Path| fs::write(dst, b"new").map_err(|e| Error::io("writing", e));
        let mut s = Staged::new(&target, write).unwrap();
        s.swap_in().unwrap();
        // a file moves onto no directory, and a directory onto no file
        fs::create_dir_all(s.tmp.path().join("out/x")).unwrap();
        let old = s.tmp.path().join("old");
        let kept = s.swap_out().expect("the old entry is kept");
        drop(s);
        assert!(kept.contains(&*old.to_string_lossy()), "{kept}");
        assert_eq!(fs::read(old.join("old")).unwrap(), b"old");
    }

    /// A log line loses the configured URI and keeps every other byte.
    #[test]
    fn scrub_bytes_redacts_only_the_uri() {
        let cfg = cfg();
        let line = b"\xff mock://h?token=s, mock://h?token=s\n".to_vec();
        assert_eq!(scrub_bytes(&cfg, line), b"\xff mock://h, mock://h\n");
        assert_eq!(scrub_bytes(&cfg, b"\xfe plain".to_vec()), b"\xfe plain");
    }

    /// A stream loses the URI wherever its chunks split it, and keeps every
    /// other byte.
    #[test]
    fn a_scrubbed_stream_redacts_a_uri_across_chunks() {
        let cfg = cfg();
        let log = b"\xffmock://h?token=smock://h?token=s mock://h?tok mock://h?token=s";
        let want = scrub_bytes(&cfg, log.to_vec());
        assert_eq!(want, b"\xffmock://hmock://h mock://h?tok mock://h");
        for a in 0..=log.len() {
            for b in a..=log.len() {
                let mut s = Scrubber::new(&cfg);
                let mut got = s.feed(&log[..a]);
                got.extend(s.feed(&log[a..b]));
                got.extend(s.feed(&log[b..]));
                got.extend(s.finish());
                assert_eq!(got, want, "split at {a} and {b}");
            }
        }
    }

    /// A stream holds back only bytes the URI may start in.
    #[test]
    fn a_scrubbed_stream_holds_only_what_may_start_the_uri() {
        let cfg = cfg();
        let mut s = Scrubber::new(&cfg);
        assert_eq!(s.feed(b"plain"), b"plain");
        assert_eq!(s.feed(b" at mock://h?to"), b" at ");
        assert_eq!(s.feed(b"ken=s!"), b"mock://h!");
        assert!(s.finish().is_empty());
    }

    /// stderr loses the URI before the tail drops its oldest bytes, which
    /// could cut the URI to a part no scrub matches.
    #[test]
    fn a_stderr_tail_keeps_no_part_of_the_uri() {
        let cfg = cfg();
        let mut stderr = b"mock://h?token=s\n".to_vec();
        // what the tail drops ends inside the URI
        stderr.resize(MAX_STDERR_BYTES + 4, b'.');
        let tail = StderrTail::default();
        drain_stderr(&stderr[..], &tail, &cfg);
        let got = stderr_suffix(&tail, false);
        assert!(got.ends_with("...") && !got.contains("token"), "{got}");
    }

    /// Paths go out in requests that fit the message size, each one whole.
    #[test]
    fn pack_fills_each_run_up_to_its_budget() {
        let len = |s: &&str| s.len();
        assert_eq!(
            pack(["aa", "bb", "c", "dddd", "e"], 4, len),
            [vec!["aa", "bb"], vec!["c"], vec!["dddd"], vec!["e"]]
        );
        assert!(pack(Vec::<&str>::new(), 4, len).is_empty());
    }
}
