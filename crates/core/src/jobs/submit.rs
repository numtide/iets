//! `eval-jobs --submit`: streams evaluated jobs, their store derivation graph,
//! and missing source contents to a `nix.eval.v1.SubmissionService`
//! endpoint over ConnectRPC (HTTP/2).

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::result;
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use buffa::MessageField;
use buffa::bytes::Bytes;
use connectrpc::client::{BidiRecvHalf, ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{CompressionRegistry, ConnectError, Protocol, StreamMessage, ZstdProvider};
use http::Uri;
use http::header::{AUTHORIZATION, HeaderValue};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use percent_encoding::percent_decode_str;
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tower::service_fn;

use super::line::{ErrorLine, Job, Line};
use super::lower::{
    BATCH_TARGET_BYTES, ByteSlab, EVENT_OVERHEAD, FilterHint, Filters, HandleMaps,
    INLINE_MAX_BYTES, MAX_FRAME_BYTES, SourceWriter, encode_build_node, encode_error_bounded,
    encode_nar, encode_observation, encode_outputs, encode_source_node, encode_target, frame_size,
    is_portable_obs, modulo_bytes, offered_outputs, shared_bytes, store_path_digest,
    store_path_with_digest,
};
use super::proto;
use super::proto::__buffa::view::oneof::submit_response::Message as RespMsgView;
use super::proto::SubmissionServiceClient;
use super::proto::eval_event::Event;
use super::proto::source_node::Delivery;
use super::proto::submit_request::Message as ReqMsg;
use crate::builtins::derivation::DrvState;
use crate::builtins::store_hooks;
use crate::error::{Error, Result};
use crate::eval::{Evaluator, Known};
use crate::fetch::http::{Url, netrc_authorization, tls_config};
use crate::parallel::shared::SharedMap;
use crate::remote::plan::load_drv;
use crate::session;
use crate::store::drv::{
    Derivation, DrvError, DrvHash, hash_derivation_modulo, load_derivation_from_store,
};
use crate::store::hash::{base16_decode, base16_encode_into};
use crate::store::path::{StorePath, store_dir};
use crate::store::source::{SourceKind, SourceOrigin, Src, SrcPath};
use crate::syntax::symbol::{FxHashMap, FxHashSet};
use crate::sys::path_to_internal;
use crate::trace::run::LazyTables;
use crate::trace::{Kind as TraceKind, Obs, dedupe_obs};

const PRODUCER: &str = concat!("iets/", env!("CARGO_PKG_VERSION"));
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
const QUEUE_CAPACITY: usize = 256;
const SEND_QUEUE_CAPACITY: usize = 8;
/// Offer waves without a reply. They all fit in the send queue, so offering
/// never waits for a server that waits for its replies to be read.
const MAX_PENDING_WAVES: usize = SEND_QUEUE_CAPACITY;
const MAX_JOB_BATCH: usize = 64;
/// Top-down frontier waves before expanding the remaining unseen closure into
/// chunked waves, keeping warm runs to 1-4 RTTs and deep cold DAGs bounded.
const TOP_DOWN_LEVELS: usize = 4;
const MAX_OFFER_ITEMS: usize = 1024;
const H2_MAX_SEND_BUF_BYTES: usize = 2 * 1024 * 1024;
const ZSTD_LEVEL: i32 = 1;

/// Callback invoked on the submit thread when a queued `Line::Job` settles as
/// either a submitted `Line::Job` or a non-fatal `Line::Error`.
pub type SettledFn = Box<dyn FnMut(Line) + Send>;

/// Opaque 16-byte identifier shared by every stream of a multi-process run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunId([u8; 16]);

impl RunId {
    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|e| Error::io("generating submission run id", io::Error::other(e)))?;
        Ok(Self(bytes))
    }

    pub fn to_hex(self) -> String {
        let mut s = String::with_capacity(32);
        base16_encode_into(&mut s, &self.0);
        s
    }

    pub fn parse_hex(s: &str) -> Result<Self> {
        let raw = base16_decode(s)
            .map_err(|e| Error::Usage(format!("invalid submission run id '{s}': {e}")))?;
        let bytes: [u8; 16] = raw.try_into().map_err(|_| {
            Error::Usage(format!(
                "invalid submission run id '{s}': expected 32 hex digits"
            ))
        })?;
        Ok(Self(bytes))
    }

    fn to_bytes(self) -> Bytes {
        Bytes::copy_from_slice(&self.0)
    }
}

#[derive(Clone)]
enum Target {
    Tcp {
        host: String,
        port: u16,
        tls: bool,
    },
    #[cfg(unix)]
    Unix(PathBuf),
}

/// Validated `--submit` endpoint with credentials stripped from `base_uri` and
/// redacted from `Display` and `Debug`.
#[derive(Clone)]
pub struct SubmitEndpoint {
    target: Target,
    base_uri: Uri,
    display: String,
    authorization: Option<HeaderValue>,
}

impl fmt::Display for SubmitEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display)
    }
}

impl fmt::Debug for SubmitEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubmitEndpoint")
            .field("endpoint", &self.display)
            .field("authenticated", &self.authorization.is_some())
            .finish()
    }
}

impl SubmitEndpoint {
    /// Parses `http://`, `https://`, or `unix://` submission URLs.
    ///
    /// Supports `?token-file=<path>` on `https://` and `unix://`, plus URL
    /// `user:password` and `netrc-file` on `https://`. Rejects credentials on
    /// cleartext `http://`.
    pub fn parse(raw: &str) -> Result<Self> {
        if let Some(rest) = raw.strip_prefix("unix://") {
            return Self::parse_unix(rest);
        }
        let mut parsed =
            url::Url::parse(raw).map_err(|e| Error::Usage(format!("invalid --submit URL: {e}")))?;
        if parsed.fragment().is_some() {
            return Err(Error::Usage(
                "--submit URL must not contain a fragment".into(),
            ));
        }
        let is_https = match parsed.scheme() {
            "http" => false,
            "https" => true,
            other => {
                return Err(Error::Usage(format!(
                    "--submit URL scheme '{other}' is not supported; use http://, https://, or unix://"
                )));
            }
        };
        let host = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| Error::Usage("--submit URL is missing a host".into()))?
            .trim_matches(['[', ']'])
            .to_string();
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| Error::Usage("--submit URL is missing a port".into()))?;
        let token_file = parse_query(parsed.query())?;
        let has_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
        if !is_https && (token_file.is_some() || has_userinfo) {
            return Err(Error::Usage(
                "--submit refuses credentials over cleartext http://; use https:// or unix://"
                    .into(),
            ));
        }
        if token_file.is_some() && has_userinfo {
            return Err(Error::Usage(
                "--submit URL cannot combine userinfo with token-file".into(),
            ));
        }
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        let display = parsed.as_str().trim_end_matches('/').to_string();
        let base_uri: Uri = display
            .parse()
            .map_err(|e| Error::Usage(format!("invalid --submit URI '{display}': {e}")))?;

        let auth_str = if let Some(path) = token_file {
            Some(read_bearer_token(&path)?)
        } else if is_https {
            let u =
                Url::parse(raw).map_err(|e| Error::Usage(format!("invalid --submit URL: {e}")))?;
            u.basic()
                .or_else(|| netrc_authorization(raw, &[]))
                .map(|(_, v)| v)
        } else {
            None
        };
        let authorization = auth_str.map(|v| sensitive_header(&v)).transpose()?;
        let target = Target::Tcp {
            host,
            port,
            tls: is_https,
        };
        Ok(Self {
            target,
            base_uri,
            display,
            authorization,
        })
    }

    #[cfg(unix)]
    fn parse_unix(rest: &str) -> Result<Self> {
        if rest.contains('#') {
            return Err(Error::Usage(
                "--submit URL must not contain a fragment".into(),
            ));
        }
        let (path_part, query) = match rest.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (rest, None),
        };
        let decoded = percent_decode_str(path_part).decode_utf8().map_err(|e| {
            Error::Usage(format!(
                "invalid percent-encoding in --submit unix:// path: {e}"
            ))
        })?;
        if decoded.is_empty() {
            return Err(Error::Usage(
                "--submit unix:// URL is missing a socket path".into(),
            ));
        }
        let path = PathBuf::from(decoded.as_ref());
        let token_file = parse_query(query)?;
        let authorization = token_file
            .map(|p| read_bearer_token(&p).and_then(|v| sensitive_header(&v)))
            .transpose()?;
        let display = format!("unix://{}", path.display());
        Ok(Self {
            target: Target::Unix(path),
            base_uri: Uri::from_static("http://localhost"),
            display,
            authorization,
        })
    }

    #[cfg(not(unix))]
    fn parse_unix(_rest: &str) -> Result<Self> {
        Err(Error::Unsupported(
            "--submit unix:// is only supported on Unix platforms".into(),
        ))
    }

    pub fn is_unix(&self) -> bool {
        #[cfg(unix)]
        {
            matches!(self.target, Target::Unix(_))
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

fn parse_query(query: Option<&str>) -> Result<Option<PathBuf>> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Ok(None);
    };
    let mut token_file = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k != "token-file" {
            return Err(Error::Usage(format!(
                "unknown --submit query parameter '{k}'"
            )));
        }
        if token_file.is_some() {
            return Err(Error::Usage(
                "duplicate --submit query parameter 'token-file'".into(),
            ));
        }
        let decoded = percent_decode_str(v)
            .decode_utf8()
            .map_err(|e| Error::Usage(format!("invalid percent-encoding in token-file: {e}")))?;
        if decoded.is_empty() {
            return Err(Error::Usage("--submit token-file must not be empty".into()));
        }
        token_file = Some(PathBuf::from(decoded.as_ref()));
    }
    Ok(token_file)
}

fn read_bearer_token(path: &Path) -> Result<String> {
    let raw = fs::read(path)
        .map_err(|e| Error::io(format!("cannot read token file '{}'", path.display()), e))?;
    let token = String::from_utf8(raw).map_err(|_| {
        Error::Usage(format!(
            "token file '{}' is not valid UTF-8",
            path.display()
        ))
    })?;
    let token = token.trim();
    if token.is_empty() || token.contains(['\r', '\n']) {
        return Err(Error::Usage(format!(
            "token file '{}' is empty or multi-line",
            path.display()
        )));
    }
    Ok(format!("Bearer {token}"))
}

fn sensitive_header(value: &str) -> Result<HeaderValue> {
    let mut hv = HeaderValue::from_str(value).map_err(|_| {
        Error::Usage("--submit authorization value contains invalid header bytes".into())
    })?;
    hv.set_sensitive(true);
    Ok(hv)
}

fn tls_h2() -> Result<Arc<rustls::ClientConfig>> {
    static TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    tls_config(&TLS, b"h2")
}

async fn connect_h2(endpoint: &SubmitEndpoint) -> Result<SharedHttp2Connection> {
    let builder = Http2Connection::builder()
        .establishment_timeout(CONNECT_TIMEOUT)
        .adaptive_window(true)
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(10))
        .keep_alive_while_idle(true)
        .h2_settings(|b| {
            b.max_send_buf_size(H2_MAX_SEND_BUF_BYTES);
        });
    let conn = match &endpoint.target {
        Target::Tcp { tls: false, .. } => {
            builder.connect_plaintext(endpoint.base_uri.clone()).await
        }
        Target::Tcp {
            host,
            port,
            tls: true,
        } => {
            // Dial TLS with iets's existing rustls/ring config instead of
            // enabling `connectrpc/client-tls`, which pulls in `aws-lc-rs`.
            let server_name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|e| Error::Usage(format!("invalid TLS host '{host}': {e}")))?;
            let tls = tokio_rustls::TlsConnector::from(tls_h2()?);
            let host = host.clone();
            let port = *port;
            let connector = service_fn(move |_: Uri| {
                let tls = tls.clone();
                let server_name = server_name.clone();
                let host = host.clone();
                async move {
                    let tcp = TcpStream::connect((host.as_str(), port)).await?;
                    let _ = tcp.set_nodelay(true);
                    let stream = tls.connect(server_name, tcp).await?;
                    if stream.get_ref().1.alpn_protocol() != Some(b"h2") {
                        return Err(io::Error::other(
                            "server did not negotiate HTTP/2 (ALPN h2)",
                        ));
                    }
                    Ok(TokioIo::new(stream))
                }
            });
            builder
                .connect_with_connector(connector, endpoint.base_uri.clone())
                .await
        }
        #[cfg(unix)]
        Target::Unix(path) => builder.connect_unix(path, endpoint.base_uri.clone()).await,
    }
    .map_err(|e| rpc_err(&endpoint.display, &e))?;
    Ok(conn.shared(1))
}

type RecvHalf = BidiRecvHalf<Incoming, proto::SubmitResponseView<'static>>;
type SendTask = tokio::task::JoinHandle<result::Result<(), ConnectError>>;

struct Sender {
    tx: mpsc::Sender<proto::SubmitRequest>,
    task: SendTask,
}

struct Wire {
    endpoint: String,
    sender: Option<Sender>,
    recv: RecvHalf,
    batch: Vec<proto::EvalEvent>,
    batch_bytes: usize,
    // Taken only in `Drop` so shutdown never blocks on a stalled sender.
    rt: Option<Runtime>,
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.sender = None;
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl Wire {
    fn rt(&self) -> &Runtime {
        self.rt.as_ref().expect("runtime is only taken in Drop")
    }

    fn open(endpoint: &SubmitEndpoint) -> Result<Self> {
        // One dedicated I/O worker drives HTTP/2 flow control and PINGs;
        // outbound encoding and zstd compression run on a blocking thread via
        // `spawn_blocking` so they never stall the I/O worker.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("eval-submit-io")
            .enable_all()
            .build()
            .map_err(|e| Error::io("starting submission runtime", e))?;
        let transport = rt.block_on(connect_h2(endpoint))?;
        let mut cfg = ClientConfig::new(endpoint.base_uri.clone())
            .with_protocol(Protocol::Connect)
            .proto()
            .with_default_max_message_size(MAX_FRAME_BYTES)
            .with_default_element_memory_limit(MAX_FRAME_BYTES);
        // Skip request compression on same-host Unix sockets, where copying is
        // far cheaper than zstd; use fast level 1 over TCP.
        if !endpoint.is_unix() {
            cfg = cfg
                .with_compression(
                    CompressionRegistry::new().register(ZstdProvider::with_level(ZSTD_LEVEL)),
                )
                .compress_requests("zstd");
        }
        if let Some(auth) = &endpoint.authorization {
            cfg = cfg.with_default_header(AUTHORIZATION, auth.clone());
        }
        let client = SubmissionServiceClient::new(transport, cfg);
        let stream = rt
            .block_on(client.submit())
            .map_err(|e| rpc_err(&endpoint.display, &e))?;
        let (mut send, recv) = stream.into_split();
        let (send_tx, mut send_rx) = mpsc::channel::<proto::SubmitRequest>(SEND_QUEUE_CAPACITY);
        let handle = rt.handle().clone();
        let send_task = rt.spawn_blocking(move || {
            while let Some(req) = send_rx.blocking_recv() {
                // a server that stops reading must not hang the run
                handle
                    .block_on(async { timeout(REPLY_TIMEOUT, send.send(req)).await })
                    .map_err(|_| {
                        ConnectError::deadline_exceeded(format!(
                            "the server read nothing for {}s",
                            REPLY_TIMEOUT.as_secs()
                        ))
                    })??;
            }
            send.close_send();
            Ok(())
        });
        Ok(Self {
            endpoint: endpoint.display.clone(),
            sender: Some(Sender {
                tx: send_tx,
                task: send_task,
            }),
            recv,
            batch: Vec::new(),
            batch_bytes: 0,
            rt: Some(rt),
        })
    }

    fn send_req(&mut self, msg: ReqMsg) -> Result<()> {
        let req = proto::SubmitRequest { message: Some(msg) };
        let closed = match &self.sender {
            Some(s) => s.tx.blocking_send(req).is_err(),
            None => true,
        };
        if closed {
            self.finish_send()?;
            return Err(Error::Protocol(format!(
                "--submit to {} failed: send stream closed",
                self.endpoint
            )));
        }
        Ok(())
    }

    fn finish_send(&mut self) -> Result<()> {
        let Some(Sender { tx, task }) = self.sender.take() else {
            return Ok(());
        };
        drop(tx);
        let done = self.rt().block_on(task);
        self.check_send_done(done)
    }

    fn check_send_done(
        &mut self,
        done: result::Result<result::Result<(), ConnectError>, tokio::task::JoinError>,
    ) -> Result<()> {
        match done {
            Ok(Ok(())) => Ok(()),
            Ok(Err(send_err)) => {
                // Surface the server's actual ConnectError when it closed the stream early.
                let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
                if let Ok(Err(server_err)) = rt.block_on(async {
                    timeout(
                        Duration::from_secs(5),
                        self.recv.message::<proto::SubmitResponse>(),
                    )
                    .await
                }) {
                    return Err(rpc_err(&self.endpoint, &server_err));
                }
                Err(rpc_err(&self.endpoint, &send_err))
            }
            Err(join_err) => Err(Error::Protocol(format!(
                "--submit to {} sender task failed: {join_err}",
                self.endpoint
            ))),
        }
    }

    fn recv_resp(&mut self) -> Result<Option<StreamMessage<proto::SubmitResponse>>> {
        enum Outcome {
            Msg(result::Result<Option<StreamMessage<proto::SubmitResponse>>, ConnectError>),
            SendEnded(result::Result<result::Result<(), ConnectError>, tokio::task::JoinError>),
            TimedOut,
        }
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        let outcome = rt.block_on(async {
            let recv_fut = self.recv.message::<proto::SubmitResponse>();
            let res = match &mut self.sender {
                // While `tx` is open, `task` only exits on error or panic;
                // wake immediately instead of waiting for `REPLY_TIMEOUT`.
                Some(sender) => {
                    timeout(REPLY_TIMEOUT, async {
                        tokio::select! {
                            msg = recv_fut => Outcome::Msg(msg),
                            done = &mut sender.task => Outcome::SendEnded(done),
                        }
                    })
                    .await
                }
                None => timeout(REPLY_TIMEOUT, async { Outcome::Msg(recv_fut.await) }).await,
            };
            res.unwrap_or(Outcome::TimedOut)
        });
        match outcome {
            Outcome::Msg(res) => res.map_err(|e| rpc_err(&self.endpoint, &e)),
            Outcome::SendEnded(done) => {
                self.sender = None;
                self.check_send_done(done)?;
                Err(Error::Protocol(format!(
                    "--submit to {} failed: send stream closed",
                    self.endpoint
                )))
            }
            Outcome::TimedOut => Err(Error::Protocol(format!(
                "timed out waiting for reply from {} after {}s",
                self.endpoint,
                REPLY_TIMEOUT.as_secs()
            ))),
        }
    }

    fn push_event(&mut self, event: proto::EvalEvent) -> Result<()> {
        let size = frame_size(&event, EVENT_OVERHEAD);
        self.push_event_sized(event, size)
    }

    /// Computes `event`'s frame size once and queues it if it fits within
    /// `MAX_FRAME_BYTES`, returning `Ok(false)` when oversized.
    fn try_push_event(&mut self, event: proto::EvalEvent) -> Result<bool> {
        let size = frame_size(&event, EVENT_OVERHEAD);
        if size > MAX_FRAME_BYTES {
            return Ok(false);
        }
        self.push_event_sized(event, size)?;
        Ok(true)
    }

    fn push_event_sized(&mut self, event: proto::EvalEvent, size: usize) -> Result<()> {
        if !self.batch.is_empty() && self.batch_bytes.saturating_add(size) > BATCH_TARGET_BYTES {
            self.flush_events()?;
        }
        self.batch.push(event);
        self.batch_bytes = self.batch_bytes.saturating_add(size);
        if self.batch_bytes >= BATCH_TARGET_BYTES {
            self.flush_events()?;
        }
        Ok(())
    }

    fn flush_events(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let events = mem::take(&mut self.batch);
        self.batch_bytes = 0;
        self.send_req(ReqMsg::EventBatch(Box::new(proto::EventBatch { events })))
    }

    fn close_and_verify(mut self, summary: proto::EvalSummary) -> Result<()> {
        let want = (
            summary.source_count,
            summary.build_count,
            summary.pruned_count,
            summary.target_count,
            summary.error_count,
        );
        self.push_event(proto::EvalEvent {
            event: Some(Event::Summary(Box::new(summary))),
        })?;
        self.flush_events()?;
        self.finish_send()?;

        let got = match self.recv_resp()? {
            Some(msg) => match &msg.view().message {
                Some(RespMsgView::Receipt(r)) => (
                    r.accepted_source_count,
                    r.accepted_build_count,
                    r.accepted_pruned_count,
                    r.accepted_target_count,
                    r.accepted_error_count,
                ),
                _ => {
                    return Err(Error::Protocol(format!(
                        "{} sent an unexpected message instead of SubmissionReceipt",
                        self.endpoint
                    )));
                }
            },
            None => {
                return Err(Error::Protocol(format!(
                    "{} closed the stream without a SubmissionReceipt",
                    self.endpoint
                )));
            }
        };
        if self.recv_resp()?.is_some() {
            return Err(Error::Protocol(format!(
                "{} sent trailing messages after SubmissionReceipt",
                self.endpoint
            )));
        }
        if got != want {
            return Err(Error::Protocol(format!(
                "{} receipt mismatch: accepted (sources={:?}, builds={:?}, pruned={:?}, targets={:?}, errors={:?}), sent (sources={:?}, builds={:?}, pruned={:?}, targets={:?}, errors={:?})",
                self.endpoint,
                got.0,
                got.1,
                got.2,
                got.3,
                got.4,
                want.0,
                want.1,
                want.2,
                want.3,
                want.4,
            )));
        }
        Ok(())
    }
}

fn rpc_err(endpoint: &str, err: &ConnectError) -> Error {
    Error::Protocol(format!("--submit to {endpoint} failed: {err}"))
}

fn header_event(run_id: Option<RunId>) -> proto::EvalEvent {
    proto::EvalEvent {
        event: Some(Event::Header(Box::new(proto::StreamHeader {
            store_dir: Some(store_dir().to_string()),
            producer: Some(PRODUCER.to_string()),
            run_id: run_id.map(RunId::to_bytes),
        }))),
    }
}

/// Counts of records accepted by the server on one stream.
#[derive(Clone, Copy, Debug, Default)]
pub struct SubmitStats {
    pub sources: u64,
    pub builds: u64,
    pub pruned: u64,
    pub targets: u64,
    pub errors: u64,
}

/// Read set passed to [`Submitter::read_set`] before closing a stream.
pub enum ReadSet {
    Complete(Vec<Obs>),
    Incomplete,
}

impl ReadSet {
    /// Captures the evaluator's recorded read set. When `keep_trace` is true,
    /// leaves the observations in place for a later tracing-cache write.
    pub fn capture(ev: &Evaluator, keep_trace: bool) -> Self {
        let trace = ev.trace();
        if !trace.is_cacheable() {
            return Self::Incomplete;
        }
        let obs = if keep_trace {
            trace.snapshot()
        } else {
            trace.take()
        };
        Self::Complete(obs)
    }
}

enum Msg {
    Line(Line),
    Fatal(String),
    ReadSet(ReadSet),
}

/// Background ConnectRPC submission handle. Owns its own OS thread and Tokio
/// runtime so evaluator fibers never touch async runtime thread-locals.
pub struct Submitter {
    tx: mpsc::Sender<Msg>,
    thread: JoinHandle<Result<SubmitStats>>,
}

impl Submitter {
    pub fn start(
        ev: &Evaluator,
        endpoint: SubmitEndpoint,
        run_id: Option<RunId>,
        on_settled: Option<SettledFn>,
    ) -> Result<Self> {
        let confined_mode = ev.confined().then(|| store_hooks::mode_name(ev));
        Self::spawn(
            SubmitInputs::Live {
                drv: ev.drv.clone(),
                known: ev.known.clone(),
            },
            confined_mode,
            endpoint,
            run_id,
            on_settled,
        )
    }

    /// Starts a single submission stream over lazily indexed cached tables,
    /// without building an evaluator or decoding pruned derivations.
    pub fn start_from_tables(
        tables: LazyTables,
        pure: bool,
        restrict_eval: bool,
        endpoint: SubmitEndpoint,
    ) -> Result<Self> {
        let confined_mode =
            (pure || restrict_eval).then(|| store_hooks::mode_name_for(restrict_eval));
        Self::spawn(
            SubmitInputs::Cached(tables),
            confined_mode,
            endpoint,
            None,
            None,
        )
    }

    fn spawn(
        inputs: SubmitInputs,
        confined_mode: Option<&'static str>,
        endpoint: SubmitEndpoint,
        run_id: Option<RunId>,
        on_settled: Option<SettledFn>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let thread = thread::Builder::new()
            .name("eval-submit".into())
            // hashing a derivation recurses through inputs missing from the
            // modulo-hash cache (for example, an entry without Part::DrvHashes)
            .stack_size(64 << 20)
            .spawn(session::bind(move || {
                let allow_local_hint = endpoint.is_unix();
                let mut wire = Wire::open(&endpoint)?;
                wire.push_event(header_event(run_id))?;
                let session = SubmitSession {
                    wire,
                    inputs,
                    confined_mode,
                    allow_local_hint,
                    is_worker: run_id.is_some(),
                    on_settled,
                    next_handle: 1,
                    next_wave: 1,
                    sources: FxHashMap::default(),
                    builds: FxHashMap::default(),
                    filters: Filters::default(),
                    slab: ByteSlab::default(),
                    stats: SubmitStats::default(),
                    had_fatal: false,
                    had_unsent: false,
                    read_set: None,
                };
                session.run(rx)
            }))
            .map_err(|e| Error::io("spawning eval-submit thread", e))?;
        Ok(Self { tx, thread })
    }

    pub fn push(&self, line: Line) {
        let _ = self.tx.blocking_send(Msg::Line(line));
    }

    pub fn fatal(&self, message: String) {
        let _ = self.tx.blocking_send(Msg::Fatal(message));
    }

    pub fn read_set(&self, read_set: ReadSet) {
        let _ = self.tx.blocking_send(Msg::ReadSet(read_set));
    }

    pub fn finish(self) -> Result<SubmitStats> {
        drop(self.tx);
        self.thread
            .join()
            .map_err(|_| Error::Protocol("eval-submit thread panicked".into()))?
    }
}

/// Sends the coordinator's closing stream for a multi-process `--submit` run.
pub fn submit_run_end(
    endpoint: &SubmitEndpoint,
    run_id: RunId,
    complete: bool,
    fatal_error: Option<String>,
    read_set: bool,
    expected_part_count: u64,
) -> Result<()> {
    let mut wire = Wire::open(endpoint)?;
    wire.push_event(header_event(Some(run_id)))?;
    let mut error_count = 0u64;
    if let Some(msg) = fatal_error {
        let (ev, size) = encode_error_bounded(Vec::new(), msg, true);
        wire.push_event_sized(ev, size)?;
        error_count = 1;
    }
    let status = if complete && error_count == 0 {
        proto::RunStatus::RUN_STATUS_COMPLETE
    } else {
        proto::RunStatus::RUN_STATUS_FAILED
    };
    let read_set_status = read_set.then(|| {
        if status == proto::RunStatus::RUN_STATUS_COMPLETE {
            proto::ReadSetStatus::READ_SET_STATUS_COMPLETE.into()
        } else {
            proto::ReadSetStatus::READ_SET_STATUS_INCOMPLETE.into()
        }
    });
    wire.close_and_verify(proto::EvalSummary {
        status: Some(status.into()),
        source_count: Some(0),
        build_count: Some(0),
        pruned_count: Some(0),
        target_count: Some(0),
        error_count: Some(error_count),
        read_set_status,
        expected_part_count: Some(expected_part_count),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourcePlan {
    Cached,
    Stream,
    LocalHint,
}

struct LoadedDrv {
    drv: Arc<Derivation>,
    outputs: Vec<proto::Output>,
    modulo: Option<Bytes>,
    digest: [u8; 20],
    digest_bytes: Bytes,
    pruned: bool,
}

struct LoadedSrc {
    origin: Option<SourceOrigin>,
    nar: Option<proto::NarMetadata>,
    digest: [u8; 20],
    digest_bytes: Bytes,
    has_local_path: bool,
    plan: SourcePlan,
}

struct PendingWave {
    drv_range: (usize, usize),
    src_range: (usize, usize),
    offered_drvs: FxHashSet<[u8; 20]>,
    offered_srcs: FxHashMap<[u8; 20], bool>,
}

#[derive(Default)]
struct Batch {
    drvs: FxHashMap<StorePath, result::Result<LoadedDrv, String>>,
    srcs: FxHashMap<StorePath, result::Result<LoadedSrc, String>>,
}

enum SubmitInputs {
    Live {
        drv: DrvState,
        known: SharedMap<StorePath, Known>,
    },
    Cached(LazyTables),
}

impl SubmitInputs {
    fn known(&self) -> &SharedMap<StorePath, Known> {
        match self {
            Self::Live { known, .. } => known,
            Self::Cached(tables) => tables.known(),
        }
    }
}

struct SubmitSession {
    wire: Wire,
    inputs: SubmitInputs,
    confined_mode: Option<&'static str>,
    allow_local_hint: bool,
    is_worker: bool,
    on_settled: Option<SettledFn>,
    next_handle: u32,
    next_wave: u64,
    /// Separate maps because a `.drv` can be both built and read as a plain source file.
    sources: FxHashMap<StorePath, u32>,
    builds: FxHashMap<StorePath, u32>,
    filters: Filters,
    slab: ByteSlab,
    stats: SubmitStats,
    had_fatal: bool,
    /// A job that evaluated could not be sent, which no observation explains.
    had_unsent: bool,
    read_set: Option<ReadSet>,
}

impl SubmitSession {
    fn run(mut self, mut rx: mpsc::Receiver<Msg>) -> Result<SubmitStats> {
        let mut buf = Vec::with_capacity(MAX_JOB_BATCH);
        let mut jobs = Vec::with_capacity(MAX_JOB_BATCH);
        loop {
            let received = self.wire.rt().block_on(async {
                timeout(HEARTBEAT_INTERVAL, rx.recv_many(&mut buf, MAX_JOB_BATCH)).await
            });
            match received {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => {
                    self.wire.flush_events()?;
                    self.wire.send_req(ReqMsg::Heartbeat(Box::default()))?;
                    continue;
                }
            }
            for msg in buf.drain(..) {
                match msg {
                    Msg::Line(Line::Job(job)) => jobs.push(job),
                    // Non-fatal errors need no ordering against unrelated jobs,
                    // so emit them without splitting the negotiation batch.
                    Msg::Line(Line::Error(e)) => {
                        self.emit_error(e.attr_path, e.error, e.fatal)?;
                    }
                    Msg::Fatal(message) => {
                        self.submit_jobs(&mut jobs)?;
                        self.emit_error(Vec::new(), message, true)?;
                    }
                    Msg::ReadSet(rs) => {
                        self.read_set = Some(rs);
                    }
                }
            }
            self.submit_jobs(&mut jobs)?;
        }
        self.finish()
    }

    fn alloc_handle(&mut self) -> Result<u32> {
        let h = self.next_handle;
        self.next_handle = h.checked_add(1).ok_or_else(|| {
            Error::Plan("submission stream exceeded maximum node handle count".into())
        })?;
        Ok(h)
    }

    fn check_store_read(&self, path: &StorePath) -> Result<()> {
        if let Some(mode) = self.confined_mode
            && !self.inputs.known().lock().contains_key(path)
        {
            return Err(Error::Store(format!(
                "access to absolute path '{path}' is forbidden in {mode}"
            )));
        }
        Ok(())
    }

    fn load_drv_source(&self, path: &StorePath) -> Result<(Arc<Vec<u8>>, BTreeSet<StorePath>)> {
        match &self.inputs {
            SubmitInputs::Live { drv, .. } => {
                if let Some(aterm) = drv.aterm(path)
                    && let Some(references) = drv.references(path)
                {
                    return Ok((aterm, references));
                }
            }
            SubmitInputs::Cached(tables) => {
                if let Some((aterm, references)) = tables.aterm_and_refs(path) {
                    return Ok((Arc::new(aterm.to_vec()), references));
                }
            }
        }
        self.check_store_read(path)?;
        let (text, references, _) = load_drv(path, &|_| None)?;
        Ok((text, references))
    }

    fn read_derivation(&self, path: &StorePath) -> result::Result<Derivation, DrvError> {
        let from_store = |p: &StorePath| {
            self.check_store_read(p)
                .map_err(|e| DrvError(e.to_string()))?;
            load_derivation_from_store(p)
        };
        match &self.inputs {
            SubmitInputs::Live { drv, .. } => drv.read_derivation(path, from_store),
            SubmitInputs::Cached(tables) => match tables.aterm(path) {
                Some(aterm) => Derivation::parse(aterm, Derivation::name_from_path(path)?),
                None => from_store(path),
            },
        }
    }

    fn read_derivation_arc(&self, path: &StorePath) -> result::Result<Arc<Derivation>, DrvError> {
        match &self.inputs {
            SubmitInputs::Live { drv, .. } => drv.read_derivation_arc(path, |p| {
                self.check_store_read(p)
                    .map_err(|e| DrvError(e.to_string()))?;
                load_derivation_from_store(p)
            }),
            SubmitInputs::Cached(_) => self.read_derivation(path).map(Arc::new),
        }
    }

    fn modulo_hash(&self, path: &StorePath, drv: &Derivation) -> Result<Arc<DrvHash>> {
        let cache_lock = match &self.inputs {
            SubmitInputs::Live { drv, .. } => &*drv.hash_cache,
            SubmitInputs::Cached(tables) => {
                if let Some(hit) = tables.cached_hash(path) {
                    return Ok(hit);
                }
                tables.hash_cache()
            }
        };
        let mut cache = cache_lock.lock().unwrap();
        if let Some(hit) = cache.get(path) {
            return Ok(Arc::clone(hit));
        }
        if let SubmitInputs::Cached(tables) = &self.inputs {
            for dep in drv.input_drvs.keys() {
                if !cache.contains_key(dep)
                    && let Some(h) = tables.cached_hash(dep)
                {
                    cache.insert(dep.clone(), h);
                }
            }
        }
        let hash =
            hash_derivation_modulo(drv, false, &mut cache, &mut |p| self.read_derivation(p))?;
        cache.insert(path.clone(), Arc::clone(&hash));
        Ok(hash)
    }

    fn load_drv_entry(&mut self, path: &StorePath) -> Result<LoadedDrv> {
        let digest = store_path_digest(path)?;
        let drv = self.read_derivation_arc(path)?;
        let hash = self.modulo_hash(path, &drv)?;
        let outputs = encode_outputs(&drv, &mut self.slab)?;
        let digest_bytes = self.slab.copy(&digest);
        let modulo = modulo_bytes(&hash, &mut self.slab);
        Ok(LoadedDrv {
            drv,
            outputs,
            modulo,
            digest,
            digest_bytes,
            pruned: false,
        })
    }

    fn load_src_entry(&mut self, path: &StorePath) -> Result<LoadedSrc> {
        let digest = store_path_digest(path)?;
        let origin = match self.inputs.known().origin(path) {
            None if path.is_derivation() => {
                let (text, references) = self.load_drv_source(path)?;
                Some(SourceOrigin {
                    at: SrcPath::mem(text),
                    kind: SourceKind::Text { references },
                    nar: None,
                })
            }
            origin => origin,
        };
        let has_local_path = self.allow_local_hint
            && origin
                .as_ref()
                .is_some_and(|o| matches!(o.at.src, Src::Fs { .. }));
        let digest_bytes = self.slab.copy(&digest);
        let nar = encode_nar(origin.as_ref().and_then(|o| o.nar.as_ref()), &mut self.slab);
        Ok(LoadedSrc {
            origin,
            nar,
            digest,
            digest_bytes,
            has_local_path,
            plan: SourcePlan::Cached,
        })
    }

    fn submit_jobs(&mut self, jobs: &mut Vec<Job>) -> Result<()> {
        if jobs.is_empty() {
            return Ok(());
        }
        let mut batch = Batch::default();
        let mut drv_frontier = Vec::with_capacity(jobs.len());
        let mut seen_drv: FxHashSet<&StorePath> = FxHashSet::default();
        seen_drv.reserve(jobs.len());
        for job in jobs.iter() {
            if !self.builds.contains_key(&job.drv_path) && seen_drv.insert(&job.drv_path) {
                drv_frontier.push(job.drv_path.clone());
            }
        }
        drop(seen_drv);
        self.negotiate(&mut batch, drv_frontier)?;
        self.emit_batch_sources(&mut batch, jobs)?;

        for mut job in jobs.drain(..) {
            match self.emit_job_graph(&mut batch, &job.drv_path)? {
                Ok(handle) => {
                    let keep = self.on_settled.is_some();
                    let attr_path = if keep {
                        job.attr_path.clone()
                    } else {
                        mem::take(&mut job.attr_path)
                    };
                    let target = proto::EvalEvent {
                        event: Some(Event::Target(Box::new(encode_target(
                            &mut job, attr_path, handle, keep,
                        )))),
                    };
                    let size = frame_size(&target, EVENT_OVERHEAD);
                    if size > MAX_FRAME_BYTES {
                        let msg = format!(
                            "target binding exceeds the {MAX_FRAME_BYTES}-byte frame limit"
                        );
                        let failed_path = match target.event {
                            Some(Event::Target(t)) => t.attr_path,
                            _ => unreachable!("constructed above"),
                        };
                        let stats = job.extra.remove("stats");
                        self.emit_job_error(job.attr, failed_path, msg, stats)?;
                    } else {
                        self.wire.push_event_sized(target, size)?;
                        self.stats.targets += 1;
                        if let Some(cb) = &mut self.on_settled {
                            cb(Line::Job(job));
                        }
                    }
                }
                Err(msg) => {
                    let stats = job.extra.remove("stats");
                    self.emit_job_error(job.attr, job.attr_path, msg, stats)?;
                }
            }
        }
        Ok(())
    }

    fn emit_job_error(
        &mut self,
        attr: String,
        attr_path: Vec<String>,
        error: String,
        stats: Option<Vec<u8>>,
    ) -> Result<()> {
        if let Some(cb) = &mut self.on_settled {
            cb(Line::Error(ErrorLine {
                attr,
                attr_path: attr_path.clone(),
                error: error.clone(),
                fatal: false,
                stats,
            }));
        }
        self.had_unsent = true;
        self.emit_error(attr_path, error, false)
    }

    fn enqueue_unseen_inputs(
        &self,
        batch: &Batch,
        drv: &Derivation,
        queued_drvs: &mut FxHashSet<StorePath>,
        queued_srcs: &mut FxHashSet<StorePath>,
        next_drvs: &mut Vec<StorePath>,
        next_srcs: &mut Vec<StorePath>,
    ) {
        for dep in drv.input_drvs.keys() {
            if !self.builds.contains_key(dep)
                && !batch.drvs.contains_key(dep)
                && !queued_drvs.contains(dep)
            {
                queued_drvs.insert(dep.clone());
                next_drvs.push(dep.clone());
            }
        }
        for src in &drv.input_srcs {
            if !self.sources.contains_key(src)
                && !batch.srcs.contains_key(src)
                && !queued_srcs.contains(src)
            {
                queued_srcs.insert(src.clone());
                next_srcs.push(src.clone());
            }
        }
    }

    fn negotiate(&mut self, batch: &mut Batch, mut drv_frontier: Vec<StorePath>) -> Result<()> {
        let mut src_frontier: Vec<StorePath> = Vec::new();
        let mut queued_drvs: FxHashSet<StorePath> = FxHashSet::default();
        let mut queued_srcs: FxHashSet<StorePath> = FxHashSet::default();
        let mut level = 0usize;
        while !drv_frontier.is_empty() || !src_frontier.is_empty() {
            let expand_all = level >= TOP_DOWN_LEVELS;
            let mut offer_drvs = Vec::new();
            let mut offer_srcs = Vec::new();
            let mut drv_queue = mem::take(&mut drv_frontier);
            let mut src_queue = mem::take(&mut src_frontier);
            queued_drvs.clear();
            queued_srcs.clear();

            while let Some(p) = drv_queue.pop() {
                if self.builds.contains_key(&p) || batch.drvs.contains_key(&p) {
                    continue;
                }
                match self.load_drv_entry(&p) {
                    Ok(entry) => {
                        if expand_all {
                            self.enqueue_unseen_inputs(
                                batch,
                                &entry.drv,
                                &mut queued_drvs,
                                &mut queued_srcs,
                                &mut drv_queue,
                                &mut src_queue,
                            );
                        }
                        batch.drvs.insert(p.clone(), Ok(entry));
                        offer_drvs.push(p);
                    }
                    Err(e) => {
                        batch.drvs.insert(p, Err(e.to_string()));
                    }
                }
            }

            while let Some(p) = src_queue.pop() {
                if self.sources.contains_key(&p) || batch.srcs.contains_key(&p) {
                    continue;
                }
                match self.load_src_entry(&p) {
                    Ok(entry) => {
                        batch.srcs.insert(p.clone(), Ok(entry));
                        offer_srcs.push(p);
                    }
                    Err(e) => {
                        batch.srcs.insert(p, Err(e.to_string()));
                    }
                }
            }

            if offer_drvs.is_empty() && offer_srcs.is_empty() {
                break;
            }
            offer_drvs.sort_unstable();
            offer_srcs.sort_unstable();

            queued_drvs.clear();
            queued_srcs.clear();
            self.offer_waves(
                batch,
                (&offer_drvs, &offer_srcs),
                !expand_all,
                (&mut queued_drvs, &mut queued_srcs),
                (&mut drv_frontier, &mut src_frontier),
            )?;
            level += 1;
        }
        Ok(())
    }

    /// Offers one level in chunks and takes in the replies. Several waves are
    /// in flight, so a large cold closure does not pay one RTT per 1,024 items.
    fn offer_waves(
        &mut self,
        batch: &mut Batch,
        (offer_drvs, offer_srcs): (&[StorePath], &[StorePath]),
        enqueue_children: bool,
        queued: (&mut FxHashSet<StorePath>, &mut FxHashSet<StorePath>),
        next: (&mut Vec<StorePath>, &mut Vec<StorePath>),
    ) -> Result<()> {
        let mut pending: FxHashMap<u64, PendingWave> = FxHashMap::default();
        let mut carry: Option<(proto::OfferedNode, usize, [u8; 20])> = None;
        let mut flushed = false;
        let mut di = 0usize;
        let mut si = 0usize;

        while di < offer_drvs.len() || si < offer_srcs.len() {
            let d_start = di;
            let s_start = si;
            let mut nodes = Vec::new();
            let mut sources = Vec::new();
            let mut offered_drvs: FxHashSet<[u8; 20]> = FxHashSet::default();
            let mut offered_srcs: FxHashMap<[u8; 20], bool> = FxHashMap::default();
            let mut approx_bytes = 16usize;

            while di < offer_drvs.len() && nodes.len() < MAX_OFFER_ITEMS {
                let (node, cost, digest) = if let Some(saved) = carry.take() {
                    saved
                } else {
                    let p = &offer_drvs[di];
                    let Ok(entry) = &batch.drvs[p] else {
                        di += 1;
                        continue;
                    };
                    let node = proto::OfferedNode {
                        drv_digest: Some(entry.digest_bytes.clone()),
                        hash_derivation_modulo: entry.modulo.clone(),
                        outputs: offered_outputs(&entry.outputs),
                    };
                    let cost = frame_size(&node, 8);
                    if cost.saturating_add(16) > MAX_FRAME_BYTES {
                        batch.drvs.insert(
                            p.clone(),
                            Err(format!(
                                "derivation '{p}' offer exceeds the {MAX_FRAME_BYTES}-byte frame limit"
                            )),
                        );
                        di += 1;
                        continue;
                    }
                    (node, cost, entry.digest)
                };
                if !nodes.is_empty() && approx_bytes.saturating_add(cost) > BATCH_TARGET_BYTES {
                    carry = Some((node, cost, digest));
                    break;
                }
                offered_drvs.insert(digest);
                nodes.push(node);
                approx_bytes = approx_bytes.saturating_add(cost);
                di += 1;
            }

            while si < offer_srcs.len() && nodes.len() + sources.len() < MAX_OFFER_ITEMS {
                // Each OfferedSource is at most ~72 bytes (20B digest + 32B NAR + size + bool).
                const SRC_COST: usize = 72;
                if (!nodes.is_empty() || !sources.is_empty())
                    && approx_bytes.saturating_add(SRC_COST) > BATCH_TARGET_BYTES
                {
                    break;
                }
                let Ok(entry) = &batch.srcs[&offer_srcs[si]] else {
                    si += 1;
                    continue;
                };
                offered_srcs.insert(entry.digest, entry.has_local_path);
                sources.push(proto::OfferedSource {
                    digest: Some(entry.digest_bytes.clone()),
                    nar: entry.nar.clone().into(),
                    has_local_path: entry.has_local_path.then_some(true),
                });
                approx_bytes = approx_bytes.saturating_add(SRC_COST);
                si += 1;
            }

            if nodes.is_empty() && sources.is_empty() {
                continue;
            }
            let wave_id = self.next_wave;
            self.next_wave = wave_id
                .checked_add(1)
                .ok_or_else(|| Error::Protocol("submission wave_id overflow".into()))?;
            if pending.len() >= MAX_PENDING_WAVES {
                self.recv_offer_wave(
                    batch,
                    &mut pending,
                    (offer_drvs, offer_srcs),
                    enqueue_children,
                    (&mut *queued.0, &mut *queued.1),
                    (&mut *next.0, &mut *next.1),
                )?;
            }
            if !flushed {
                self.wire.flush_events()?;
                flushed = true;
            }
            self.wire
                .send_req(ReqMsg::OfferNodes(Box::new(proto::OfferNodes {
                    wave_id: Some(wave_id),
                    nodes,
                    sources,
                })))?;
            pending.insert(
                wave_id,
                PendingWave {
                    drv_range: (d_start, di),
                    src_range: (s_start, si),
                    offered_drvs,
                    offered_srcs,
                },
            );
        }
        while !pending.is_empty() {
            self.recv_offer_wave(
                batch,
                &mut pending,
                (offer_drvs, offer_srcs),
                enqueue_children,
                (&mut *queued.0, &mut *queued.1),
                (&mut *next.0, &mut *next.1),
            )?;
        }
        Ok(())
    }

    fn recv_offer_wave(
        &mut self,
        batch: &mut Batch,
        pending: &mut FxHashMap<u64, PendingWave>,
        (offer_drvs, offer_srcs): (&[StorePath], &[StorePath]),
        enqueue_children: bool,
        (queued_drvs, queued_srcs): (&mut FxHashSet<StorePath>, &mut FxHashSet<StorePath>),
        (next_drvs, next_srcs): (&mut Vec<StorePath>, &mut Vec<StorePath>),
    ) -> Result<()> {
        let resp = self.wire.recv_resp()?.ok_or_else(|| {
            Error::Protocol("server closed stream while awaiting RequestNodes".into())
        })?;
        let Some(RespMsgView::RequestNodes(req)) = &resp.view().message else {
            return Err(Error::Protocol(
                "expected RequestNodes, got another message".into(),
            ));
        };
        let Some(wave_id) = req.wave_id else {
            return Err(Error::Protocol("RequestNodes is missing wave_id".into()));
        };
        let Some(wave) = pending.remove(&wave_id) else {
            return Err(Error::Protocol(format!(
                "RequestNodes wave_id mismatch: unexpected {wave_id}"
            )));
        };

        let missing_drvs = parse_digest_set(
            req.missing_drv_digests.iter().copied(),
            "missing_drv_digests",
            |d| wave.offered_drvs.contains(d),
        )?;
        let missing_srcs = parse_digest_set(
            req.missing_source_digests.iter().copied(),
            "missing_source_digests",
            |d| wave.offered_srcs.contains_key(d),
        )?;
        let local_srcs = parse_digest_set(
            req.local_source_digests.iter().copied(),
            "local_source_digests",
            |d| wave.offered_srcs.contains_key(d),
        )?;
        for d in &local_srcs {
            if !wave.offered_srcs[d] {
                return Err(Error::Protocol(
                    "RequestNodes.local_source_digests names a source without has_local_path"
                        .into(),
                ));
            }
            if missing_srcs.contains(d) {
                return Err(Error::Protocol(
                    "RequestNodes lists the same source in missing_source_digests and local_source_digests"
                        .into(),
                ));
            }
        }

        for p in &offer_drvs[wave.drv_range.0..wave.drv_range.1] {
            let pruned = match batch.drvs.get_mut(p) {
                Some(Ok(entry)) => {
                    entry.pruned = !missing_drvs.contains(&entry.digest);
                    entry.pruned
                }
                _ => continue,
            };
            if !pruned
                && enqueue_children
                && let Ok(entry) = &batch.drvs[p]
            {
                self.enqueue_unseen_inputs(
                    batch,
                    &entry.drv,
                    queued_drvs,
                    queued_srcs,
                    next_drvs,
                    next_srcs,
                );
            }
        }

        for p in &offer_srcs[wave.src_range.0..wave.src_range.1] {
            let plan = match batch.srcs.get_mut(p) {
                Some(Ok(entry)) => {
                    entry.plan = if missing_srcs.contains(&entry.digest) {
                        SourcePlan::Stream
                    } else if local_srcs.contains(&entry.digest) {
                        SourcePlan::LocalHint
                    } else {
                        SourcePlan::Cached
                    };
                    entry.plan
                }
                _ => continue,
            };
            if plan != SourcePlan::Cached
                && let Ok(entry) = &batch.srcs[p]
                && let Some(refs) = entry.origin.as_ref().and_then(SourceOrigin::text_refs)
            {
                for r in refs {
                    if !self.sources.contains_key(r)
                        && !batch.srcs.contains_key(r)
                        && !queued_srcs.contains(r)
                    {
                        queued_srcs.insert(r.clone());
                        next_srcs.push(r.clone());
                    }
                }
            }
        }
        Ok(())
    }

    /// Emits every source reachable from an unpruned derivation of `jobs`
    /// before any `BuildNode`, so per-source `SourceData` flushes do not split
    /// `BuildNode` `EventBatch` frames and their compression window.
    fn emit_batch_sources(&mut self, batch: &mut Batch, jobs: &[Job]) -> Result<()> {
        if batch.srcs.is_empty() {
            return Ok(());
        }
        let mut src_roots = Vec::new();
        {
            let mut seen_drvs: FxHashSet<&StorePath> = FxHashSet::default();
            let mut seen_srcs: FxHashSet<&StorePath> = FxHashSet::default();
            let mut drv_stack: Vec<&StorePath> = jobs.iter().map(|j| &j.drv_path).collect();
            while let Some(p) = drv_stack.pop() {
                if self.builds.contains_key(p) || !seen_drvs.insert(p) {
                    continue;
                }
                let Some(Ok(entry)) = batch.drvs.get(p) else {
                    continue;
                };
                if entry.pruned {
                    continue;
                }
                for src in &entry.drv.input_srcs {
                    if !self.sources.contains_key(src) && seen_srcs.insert(src) {
                        src_roots.push(src.clone());
                    }
                }
                for dep in entry.drv.input_drvs.keys() {
                    if !self.builds.contains_key(dep) && !seen_drvs.contains(dep) {
                        drv_stack.push(dep);
                    }
                }
            }
        }
        src_roots.sort_unstable();
        for src in src_roots {
            if let Err(msg) = self.emit_source_closure(batch, &src)? {
                batch.srcs.insert(src, Err(msg));
            }
        }
        Ok(())
    }

    /// Emits `root` and its unemitted `text_refs` in iterative post-order.
    /// Outer `Err` is a fatal transport/protocol error; inner `Err` is a
    /// per-source failure stored in `batch.srcs` for dependent jobs to report.
    fn emit_source_closure(
        &mut self,
        batch: &mut Batch,
        root: &StorePath,
    ) -> Result<result::Result<(), String>> {
        enum Step {
            Visit(StorePath),
            Emit(StorePath),
        }
        if self.sources.contains_key(root) {
            return Ok(Ok(()));
        }
        let mut stack = vec![Step::Visit(root.clone())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(p) => {
                    if self.sources.contains_key(&p) {
                        continue;
                    }
                    let entry = match batch.srcs.get(&p) {
                        Some(Ok(entry)) => entry,
                        Some(Err(err)) => return Ok(Err(err.clone())),
                        None => return Ok(Err(format!("missing source '{p}' in batch"))),
                    };
                    stack.push(Step::Emit(p));
                    if entry.plan != SourcePlan::Cached
                        && let Some(refs) = entry.origin.as_ref().and_then(SourceOrigin::text_refs)
                    {
                        for r in refs.iter().rev() {
                            if !self.sources.contains_key(r) {
                                stack.push(Step::Visit(r.clone()));
                            }
                        }
                    }
                }
                Step::Emit(p) => {
                    if self.sources.contains_key(&p) {
                        continue;
                    }
                    let entry = match batch.srcs.remove(&p).expect("checked in Visit") {
                        Ok(entry) => entry,
                        Err(err) => {
                            batch.srcs.insert(p, Err(err.clone()));
                            return Ok(Err(err));
                        }
                    };
                    match self.emit_source(&p, entry)? {
                        Ok(h) => {
                            self.sources.insert(p, h);
                            self.stats.sources += 1;
                        }
                        Err(msg) => {
                            batch.srcs.insert(p, Err(msg.clone()));
                            return Ok(Err(msg));
                        }
                    }
                }
            }
        }
        Ok(Ok(()))
    }

    /// Emits `root` and its unemitted, unpruned input derivations in iterative
    /// post-order; caller must have run `emit_batch_sources` first. Outer `Err`
    /// is a fatal transport/protocol error; inner `Err` is a per-job failure
    /// message reported as a non-fatal `TargetError`.
    fn emit_job_graph(
        &mut self,
        batch: &mut Batch,
        root: &StorePath,
    ) -> Result<result::Result<u32, String>> {
        enum Step {
            Visit(StorePath),
            Emit(StorePath),
        }
        if let Some(&h) = self.builds.get(root) {
            return Ok(Ok(h));
        }
        let mut stack = vec![Step::Visit(root.clone())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(p) => {
                    if self.builds.contains_key(&p) {
                        continue;
                    }
                    let entry = match batch.drvs.get(&p) {
                        Some(Ok(entry)) => entry,
                        Some(Err(err)) => return Ok(Err(err.clone())),
                        None => return Ok(Err(format!("missing derivation '{p}' in batch"))),
                    };
                    let pruned = entry.pruned;
                    stack.push(Step::Emit(p));
                    if !pruned {
                        for dep in entry.drv.input_drvs.keys().rev() {
                            if !self.builds.contains_key(dep) {
                                stack.push(Step::Visit(dep.clone()));
                            }
                        }
                    }
                }
                Step::Emit(p) => {
                    if self.builds.contains_key(&p) {
                        continue;
                    }
                    let entry = match batch.drvs.remove(&p).expect("checked in Visit") {
                        Ok(entry) => entry,
                        Err(err) => {
                            batch.drvs.insert(p, Err(err.clone()));
                            return Ok(Err(err));
                        }
                    };
                    if !entry.pruned {
                        for src in &entry.drv.input_srcs {
                            if !self.sources.contains_key(src) {
                                let msg = match batch.srcs.get(src) {
                                    Some(Err(err)) => err.clone(),
                                    _ => format!("missing source '{src}' in batch"),
                                };
                                batch.drvs.insert(p, Err(msg.clone()));
                                return Ok(Err(msg));
                            }
                        }
                    }
                    let handle = self.alloc_handle()?;
                    let drv_path = store_path_with_digest(&p, entry.digest_bytes);
                    let pruned = entry.pruned;
                    let event = if pruned {
                        Event::Pruned(Box::new(proto::PrunedNode {
                            handle: Some(handle),
                            drv_path: MessageField::some(drv_path),
                            hash_derivation_modulo: entry.modulo,
                            outputs: entry.outputs,
                        }))
                    } else {
                        Event::Build(Box::new(encode_build_node(
                            handle,
                            drv_path,
                            &entry.drv,
                            entry.outputs,
                            entry.modulo,
                            HandleMaps {
                                sources: &self.sources,
                                builds: &self.builds,
                            },
                            &mut self.slab,
                        )))
                    };
                    if !self
                        .wire
                        .try_push_event(proto::EvalEvent { event: Some(event) })?
                    {
                        let msg = format!(
                            "derivation '{p}' exceeds the {MAX_FRAME_BYTES}-byte frame limit"
                        );
                        batch.drvs.insert(p, Err(msg.clone()));
                        return Ok(Err(msg));
                    }
                    self.builds.insert(p, handle);
                    if pruned {
                        self.stats.pruned += 1;
                    } else {
                        self.stats.builds += 1;
                    }
                }
            }
        }
        Ok(Ok(self.builds[root]))
    }

    fn emit_source(
        &mut self,
        path: &StorePath,
        entry: LoadedSrc,
    ) -> Result<result::Result<u32, String>> {
        let LoadedSrc {
            origin,
            nar,
            digest_bytes,
            plan,
            ..
        } = entry;
        // Resolve the readable SrcPath before allocating/emitting a streamed node
        // when this is a pre-existing store object (e.g. builtins.storePath).
        if plan == SourcePlan::Stream
            && origin.is_none()
            && let Err(e) = self.check_store_read(path)
        {
            return Ok(Err(e.to_string()));
        }

        let handle = self.alloc_handle()?;
        let (delivery, mut needs_stream) = match (plan, origin.as_ref().map(|o| &o.at.src)) {
            (SourcePlan::Cached, _) => (None, false),
            (SourcePlan::Stream, Some(Src::Mem(b))) if b.len() <= INLINE_MAX_BYTES => (
                Some(Delivery::InlineContent(proto::InlineContent {
                    content: Some(shared_bytes(Arc::clone(b))),
                })),
                false,
            ),
            (SourcePlan::LocalHint, Some(Src::Fs { accepted, .. })) => {
                let full = origin
                    .as_ref()
                    .and_then(|o| o.at.local())
                    .expect("Src::Fs has a local path");
                match self.filters.below(accepted, &full) {
                    FilterHint::TooLarge => (
                        Some(Delivery::Streamed(proto::StreamedContent::default())),
                        true,
                    ),
                    FilterHint::Unfiltered => (
                        Some(Delivery::LocalHint(proto::LocalPath {
                            path: Some(Bytes::from(path_to_internal(&full))),
                            filter: MessageField::none(),
                        })),
                        false,
                    ),
                    FilterHint::Filtered(filter) => (
                        Some(Delivery::LocalHint(proto::LocalPath {
                            path: Some(Bytes::from(path_to_internal(&full))),
                            filter: MessageField::some(filter),
                        })),
                        false,
                    ),
                }
            }
            (SourcePlan::Stream | SourcePlan::LocalHint, _) => (
                Some(Delivery::Streamed(proto::StreamedContent::default())),
                true,
            ),
        };

        let is_local_hint = matches!(delivery, Some(Delivery::LocalHint(_)));
        let node = encode_source_node(
            handle,
            store_path_with_digest(path, digest_bytes),
            nar,
            origin.as_ref(),
            &self.sources,
            delivery,
            &mut self.slab,
        );
        let mut ev = proto::EvalEvent {
            event: Some(Event::Source(Box::new(node))),
        };
        let mut size = frame_size(&ev, EVENT_OVERHEAD);
        if size > MAX_FRAME_BYTES && is_local_hint {
            // Oversized LocalPath/PathFilter: swap to chunked streaming in place.
            if let Some(Event::Source(node)) = &mut ev.event {
                node.delivery = Some(Delivery::Streamed(proto::StreamedContent::default()));
            }
            needs_stream = true;
            size = frame_size(&ev, EVENT_OVERHEAD);
        }
        if size > MAX_FRAME_BYTES {
            return Ok(Err(format!(
                "source '{path}' metadata exceeds the {MAX_FRAME_BYTES}-byte frame limit"
            )));
        }
        self.wire.push_event_sized(ev, size)?;
        if !needs_stream {
            return Ok(Ok(handle));
        }

        // Flush so the server sees SourceNode strictly before its SourceData frames.
        self.wire.flush_events()?;
        let src_path = match origin {
            Some(o) => o.at,
            None => SrcPath::fs(path.on_disk(), None),
        };
        let wire = &mut self.wire;
        let mut writer = SourceWriter::new(handle, &mut self.slab, |frame| {
            wire.send_req(ReqMsg::SourceData(Box::new(frame)))
        });
        let streamed = match &src_path.src {
            Src::Mem(b) => writer.write_bytes(shared_bytes(Arc::clone(b))),
            _ => src_path.visit(&mut writer),
        };
        match streamed {
            Ok(()) => {
                writer.finish()?;
                Ok(Ok(handle))
            }
            Err(io_err) => {
                if let Some(transport_err) = writer.transport_err.take() {
                    return Err(transport_err);
                }
                let msg = format!("cannot read source '{path}': {io_err}");
                writer.abort(msg.clone())?;
                Ok(Err(msg))
            }
        }
    }

    fn emit_error(&mut self, attr_path: Vec<String>, message: String, fatal: bool) -> Result<()> {
        if fatal {
            self.had_fatal = true;
        }
        self.stats.errors += 1;
        let (ev, size) = encode_error_bounded(attr_path, message, fatal);
        self.wire.push_event_sized(ev, size)
    }

    fn emit_read_set(&mut self, read_set: ReadSet) -> Result<proto::ReadSetStatus> {
        const OBS_OVERHEAD: usize = 16;
        let ReadSet::Complete(obs) = read_set else {
            return Ok(proto::ReadSetStatus::READ_SET_STATUS_INCOMPLETE);
        };
        if self.had_fatal || self.had_unsent || !obs.iter().all(is_portable_obs) {
            return Ok(proto::ReadSetStatus::READ_SET_STATUS_INCOMPLETE);
        }
        let obs = compact_regular_file_stats(obs);
        let mut batch = Vec::new();
        let mut batch_bytes = 0usize;
        for item in &obs {
            let Some(encoded) = encode_observation(item, &mut self.slab) else {
                continue;
            };
            let size = frame_size(&encoded, OBS_OVERHEAD);
            if size.saturating_add(EVENT_OVERHEAD) > MAX_FRAME_BYTES {
                return Ok(proto::ReadSetStatus::READ_SET_STATUS_INCOMPLETE);
            }
            if !batch.is_empty() && batch_bytes.saturating_add(size) > BATCH_TARGET_BYTES {
                self.push_read_set_batch(mem::take(&mut batch))?;
                batch_bytes = 0;
            }
            batch_bytes += size;
            batch.push(encoded);
        }
        if !batch.is_empty() {
            self.push_read_set_batch(batch)?;
        }
        Ok(proto::ReadSetStatus::READ_SET_STATUS_COMPLETE)
    }

    fn push_read_set_batch(&mut self, observations: Vec<proto::Observation>) -> Result<()> {
        let ev = proto::EvalEvent {
            event: Some(Event::ReadSet(Box::new(proto::ReadSetBatch {
                observations,
            }))),
        };
        self.wire.push_event(ev)
    }

    fn finish(mut self) -> Result<SubmitStats> {
        let read_set_status = self
            .read_set
            .take()
            .map(|rs| self.emit_read_set(rs))
            .transpose()?
            .map(Into::into);
        let status = if self.is_worker {
            proto::RunStatus::RUN_STATUS_PARTIAL
        } else if self.had_fatal {
            proto::RunStatus::RUN_STATUS_FAILED
        } else {
            proto::RunStatus::RUN_STATUS_COMPLETE
        };
        let stats = self.stats;
        let summary = proto::EvalSummary {
            status: Some(status.into()),
            source_count: Some(stats.sources),
            build_count: Some(stats.builds),
            pruned_count: Some(stats.pruned),
            target_count: Some(stats.targets),
            error_count: Some(stats.errors),
            read_set_status,
            expected_part_count: None,
        };
        self.wire.close_and_verify(summary)?;
        Ok(stats)
    }
}

fn parse_digest_set<'a>(
    items: impl ExactSizeIterator<Item = &'a [u8]>,
    field: &str,
    offered: impl Fn(&[u8; 20]) -> bool,
) -> Result<FxHashSet<[u8; 20]>> {
    let mut out = FxHashSet::default();
    out.reserve(items.len());
    for raw in items {
        let d: [u8; 20] = raw.try_into().map_err(|_| {
            Error::Protocol(format!(
                "RequestNodes.{field} entry has length {}, expected 20",
                raw.len()
            ))
        })?;
        if !offered(&d) {
            return Err(Error::Protocol(format!(
                "RequestNodes.{field} contains an unoffered digest"
            )));
        }
        if !out.insert(d) {
            return Err(Error::Protocol(format!(
                "RequestNodes.{field} contains a duplicate digest"
            )));
        }
    }
    Ok(out)
}

/// Drops non-following regular-file `Stat` entries covered by a `File` read of
/// the same path, setting `follow = false` so a symlink replacement still
/// invalidates. `ReadSetBatch` is an unordered set, so folding non-adjacent
/// pairs removes worker-interleaving jitter and matches cached replay.
fn compact_regular_file_stats(mut obs: Vec<Obs>) -> Vec<Obs> {
    if !cfg!(unix) {
        return obs;
    }
    let mut regular_stats = FxHashSet::default();
    let mut files = FxHashSet::default();
    let mut had_nofollow_file = false;
    for item in &obs {
        match item {
            Obs::Stat {
                path,
                follow: false,
                kind: TraceKind::Regular,
            } => {
                regular_stats.insert(path.clone());
            }
            Obs::File { path, follow, .. } => {
                had_nofollow_file |= !follow;
                files.insert(path.clone());
            }
            _ => {}
        }
    }
    if regular_stats.is_empty() || files.is_empty() {
        return obs;
    }
    let mut tightened = false;
    obs.retain_mut(|item| match item {
        Obs::Stat {
            path,
            follow: false,
            kind: TraceKind::Regular,
        } => !files.contains(path),
        Obs::File { path, follow, .. } => {
            if *follow && regular_stats.contains(path) {
                *follow = false;
                tightened = true;
            }
            true
        }
        _ => true,
    });
    if tightened && had_nofollow_file {
        return dedupe_obs(obs);
    }
    obs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parsing_and_redaction() {
        let http = SubmitEndpoint::parse("http://127.0.0.1:8080/prefix/").unwrap();
        assert_eq!(http.to_string(), "http://127.0.0.1:8080/prefix");
        assert!(!http.is_unix());
        assert!(http.authorization.is_none());

        let https = SubmitEndpoint::parse("https://alice:s3cret@example.com:8443").unwrap();
        assert_eq!(https.to_string(), "https://example.com:8443");
        assert!(!format!("{https:?}").contains("s3cret"));
        assert!(https.authorization.as_ref().unwrap().is_sensitive());

        assert!(SubmitEndpoint::parse("http://alice:s3cret@127.0.0.1:8080").is_err());
        assert!(SubmitEndpoint::parse("http://127.0.0.1:8080?token-file=/no").is_err());
        assert!(SubmitEndpoint::parse("https://example.com?foo=bar").is_err());
        assert!(SubmitEndpoint::parse("https://example.com#frag").is_err());
        assert!(SubmitEndpoint::parse("ftp://example.com").is_err());

        let dir = tempfile::tempdir().unwrap();
        let tf = dir.path().join("tok");
        fs::write(&tf, "my-token\n").unwrap();
        let with_tok =
            SubmitEndpoint::parse(&format!("https://example.com?token-file={}", tf.display()))
                .unwrap();
        assert_eq!(with_tok.to_string(), "https://example.com");
        assert_eq!(
            with_tok.authorization.as_ref().unwrap().to_str().unwrap(),
            "Bearer my-token"
        );
        assert!(
            SubmitEndpoint::parse(&format!(
                "https://u:p@example.com?token-file={}",
                tf.display()
            ))
            .is_err()
        );

        #[cfg(unix)]
        {
            let u = SubmitEndpoint::parse(&format!(
                "unix:///run/eval.sock?token-file={}",
                tf.display()
            ))
            .unwrap();
            assert!(u.is_unix());
            assert_eq!(u.to_string(), "unix:///run/eval.sock");
            assert!(u.authorization.as_ref().unwrap().is_sensitive());
            assert!(SubmitEndpoint::parse("unix://").is_err());
        }
    }

    #[test]
    fn run_id_roundtrip() {
        let id = RunId::generate().unwrap();
        let hex = id.to_hex();
        assert_eq!(hex.len(), 32);
        assert_eq!(RunId::parse_hex(&hex).unwrap(), id);
        assert!(RunId::parse_hex("abcd").is_err());
        assert!(RunId::parse_hex(&"zz".repeat(16)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn compact_regular_file_stats_folds_non_adjacent_and_keeps_conflicts() {
        let file = |path: &[u8], follow: bool| Obs::File {
            path: path.to_vec(),
            follow,
            size: 2,
            mtime_ns: 0,
            ctime_ns: 0,
            dev: 1,
            ino: 2,
            hash: [7; 32],
        };
        let stat = |path: &[u8], follow: bool, kind: TraceKind| Obs::Stat {
            path: path.to_vec(),
            follow,
            kind,
        };
        let input = vec![
            stat(b"/a", false, TraceKind::Regular),
            stat(b"/only", false, TraceKind::Regular),
            stat(b"/missing", false, TraceKind::Missing),
            file(b"/a", true),
            stat(b"/a", false, TraceKind::Symlink),
            stat(b"/a", true, TraceKind::Regular),
            file(b"/b", false),
            stat(b"/b", false, TraceKind::Regular),
            file(b"/b", true),
        ];
        let got = compact_regular_file_stats(input);
        assert_eq!(
            got,
            vec![
                stat(b"/only", false, TraceKind::Regular),
                stat(b"/missing", false, TraceKind::Missing),
                file(b"/a", false),
                stat(b"/a", false, TraceKind::Symlink),
                stat(b"/a", true, TraceKind::Regular),
                file(b"/b", false),
            ]
        );
    }
}
