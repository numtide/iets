//! Bidirectional ConnectRPC client for `iets.eval.v1.EvalSubmissionService/Submit`.
//!
//! Runs its Tokio runtime on a dedicated I/O thread fed by a bounded async
//! channel (`tokio::sync::mpsc`) so HTTP/2 PING/WINDOW_UPDATE frames remain
//! live while Nix evaluation runs concurrently. Supports `http://`, `https://`,
//! and Unix domain sockets (`unix://`), Zstandard message compression via
//! ConnectRPC's built-in `zstd` provider, and authentication via
//! `?token-file=`, URL userinfo, or `netrc-file` (HTTPS-only). Missing
//! subgraphs are negotiated in bounded top-down frontier waves
//! (`TOP_DOWN_LEVELS = 4` before chunked closure waves) and streamed
//! frame-by-frame via [`super::stream::TargetStepper`].

use std::env;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use buffa::{Message, encoding};
use connectrpc::client::{
    BidiStream, ClientConfig, ClientTransport, Http2Connection, SharedHttp2Connection,
};
use connectrpc::{HasMessageView, StreamMessage};
use hyper::Uri;
use hyper::header::HeaderValue;
#[cfg(unix)]
use percent_encoding::percent_decode_str;
use tokio::runtime::Builder;
use tokio::sync::mpsc;
use tokio::time::timeout;
use url::form_urlencoded;

use crate::error::{Error, Result};
use crate::fetch::http::{Url, netrc_authorization};
use crate::fetch::roots::roots;
use crate::session;
use crate::store::drv::Derivation;
use crate::store::path::{StorePath, store_dir};
use crate::syntax::symbol::{FxHashMap, FxHashSet};

use super::lower::{DIGEST_LEN, LowerState};
use super::pb::iets::eval::v1::{
    EvalEvent, EvalSubmissionServiceClient, EvalSummary, EventBatch, OfferNodes, SubmissionReceipt,
    SubmitRequest, SubmitResponse, submit_request, submit_response,
};
use super::stream::{EvalEmitter, EvalError, EvalTarget};

/// Maximum targets batched into one frontier negotiation wave, matching
/// `src/jobs/instantiate.rs`.
const SUBMIT_BATCH: usize = 256;

/// Top-down frontier rounds before querying the remaining unvisited closure in
/// chunked batches. Four rounds prune cached base toolchains (`stdenv`,
/// compilers, system packages) several hops below changed roots without
/// parsing their closures, while keeping cold-graph overhead to 4 small RTTs.
const TOP_DOWN_LEVELS: usize = 4;

/// Maximum 20-byte digests per `OfferNodes` message (~360 KiB, well under
/// ConnectRPC's 4 MiB default message size limit).
const MAX_OFFER_DIGESTS: usize = 16_384;

/// Maximum `EvalEvent`s grouped into one `EventBatch` frame on `Submit`.
/// Batching lets ConnectRPC's per-message zstd compression exploit repetition
/// across derivations (e.g. shared env vars and store paths).
const MAX_EVENT_BATCH_LEN: usize = 512;

/// Uncompressed byte cap per `EventBatch` frame, well below ConnectRPC's
/// 4 MiB default message size limit. An event above it travels alone.
const MAX_EVENT_BATCH_BYTES: usize = 2 * 1024 * 1024;

/// Default per-RPC-operation I/O timeout (overridable via
/// `IETS_SUBMIT_TIMEOUT_MS`).
const DEFAULT_SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Stack size for the background submission worker thread.
const WORKER_STACK_BYTES: usize = 16 << 20;

type ResponseView = <SubmitResponse as HasMessageView>::View<'static>;
type SubmitStream = BidiStream<
    <SharedHttp2Connection as ClientTransport>::ResponseBody,
    SubmitRequest,
    ResponseView,
>;

/// Validated transport, base URI, and optional `Authorization` header for `--submit`.
pub struct PreparedSubmit {
    target: SubmitTarget,
    base_uri: Uri,
    authorization: Option<String>,
}

enum SubmitTarget {
    Http(Uri),
    Https(Uri),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl PreparedSubmit {
    /// Clean base URI (with userinfo and `?token-file=` stripped).
    pub fn base_uri(&self) -> &Uri {
        &self.base_uri
    }

    /// Resolved `Authorization` header value, if any.
    pub fn authorization(&self) -> Option<&str> {
        self.authorization.as_deref()
    }

    /// Builds the TLS configuration an `https://` endpoint connects with, so
    /// a CA file that cannot be read fails before evaluation starts.
    pub fn check_tls(&self) -> Result<()> {
        if let SubmitTarget::Https(_) = self.target {
            build_tls_config()?;
        }
        Ok(())
    }
}

enum WorkerMsg {
    Target(EvalTarget),
    Error(EvalError),
    /// The caller is done ([`EvalSubmitter::finish`]): a channel that closes
    /// without it was dropped part way, and the stream says so.
    Finish,
}

/// Handle to a background ConnectRPC `Submit` worker thread.
/// Joins the worker on drop so a mid-stream failure never detaches the thread.
pub struct EvalSubmitter {
    tx: Option<mpsc::Sender<WorkerMsg>>,
    handle: Option<JoinHandle<Result<(SubmissionReceipt, EvalSummary)>>>,
}

impl Drop for EvalSubmitter {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl EvalSubmitter {
    /// Connects to `endpoint` (`http://`, `https://`, or `unix://`) and spawns
    /// the background submission worker bound to the caller's session.
    pub fn start(
        endpoint: &str,
        state: LowerState,
        fingerprint: Vec<u8>,
        include_locations: bool,
    ) -> Result<Self> {
        Self::start_with(endpoint, state, fingerprint, include_locations, None)
    }

    /// [`Self::start`] for one worker's share of the multi-process run
    /// `run_id` (`EvalSummary.run_part`).
    pub fn start_part(
        endpoint: &str,
        state: LowerState,
        fingerprint: Vec<u8>,
        include_locations: bool,
        run_id: Vec<u8>,
    ) -> Result<Self> {
        Self::start_with(
            endpoint,
            state,
            fingerprint,
            include_locations,
            Some(run_id),
        )
    }

    fn start_with(
        endpoint: &str,
        state: LowerState,
        fingerprint: Vec<u8>,
        include_locations: bool,
        run_id: Option<Vec<u8>>,
    ) -> Result<Self> {
        let io_timeout = submit_io_timeout();
        let prepared = prepare_submit_endpoint(endpoint)?;
        let (tx, rx) = mpsc::channel::<WorkerMsg>(SUBMIT_BATCH * 2);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);

        let init = WorkerInit {
            prepared,
            io_timeout,
            state,
            fingerprint,
            include_locations,
            run_id,
        };
        let handle = thread::Builder::new()
            .name("iets-proto-submit".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(session::bind(move || run_worker(init, rx, ready_tx)))
            .map_err(|e| Error::io("spawning proto submitter thread", e))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx: Some(tx),
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err(Error::Protocol(
                    "proto submitter thread exited during connect".into(),
                ))
            }
        }
    }

    pub fn send_target(&mut self, target: EvalTarget) -> Result<()> {
        self.send_msg(WorkerMsg::Target(target))
    }

    pub fn send_error(&mut self, err: EvalError) -> Result<()> {
        self.send_msg(WorkerMsg::Error(err))
    }

    fn send_msg(&mut self, msg: WorkerMsg) -> Result<()> {
        let Some(tx) = &self.tx else {
            return Err(Error::Protocol("proto submitter already closed".into()));
        };
        if tx.blocking_send(msg).is_err() {
            // Join the worker immediately so the caller gets the real transport
            // or protocol error rather than a generic closed-channel message.
            self.tx.take();
            if let Some(h) = self.handle.take() {
                match h.join() {
                    Ok(Err(e)) => return Err(e),
                    Ok(Ok(_)) => {
                        return Err(Error::Protocol(
                            "proto submitter exited unexpectedly".into(),
                        ));
                    }
                    Err(_) => {
                        return Err(Error::Protocol("proto submitter thread panicked".into()));
                    }
                }
            }
            return Err(Error::Protocol("proto submitter closed early".into()));
        }
        Ok(())
    }

    /// Closes the input channel, waits for the worker to emit `EvalSummary`,
    /// read `SubmissionReceipt` + `END_STREAM`, and returns `(receipt, summary)`.
    pub fn finish(mut self) -> Result<(SubmissionReceipt, EvalSummary)> {
        self.send_msg(WorkerMsg::Finish)?;
        self.tx.take();
        match self.handle.take() {
            Some(h) => h
                .join()
                .map_err(|_| Error::Protocol("proto submitter thread panicked".into()))?,
            None => Err(Error::Protocol("proto submitter already finished".into())),
        }
    }
}

fn submit_io_timeout() -> Duration {
    env::var("IETS_SUBMIT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_SUBMIT_TIMEOUT)
}

fn read_bearer_token(path: &Path) -> Result<String> {
    let raw = fs::read(path).map_err(|e| {
        Error::io(
            format!("reading --submit token-file '{}'", path.display()),
            e,
        )
    })?;
    let token = String::from_utf8_lossy(&raw).trim().to_string();
    if token.is_empty() || token.contains(['\r', '\n']) {
        return Err(Error::Usage(format!(
            "--submit token-file '{}' is empty or multi-line",
            path.display()
        )));
    }
    let header = format!("Bearer {token}");
    validate_auth_header(&header)?;
    Ok(header)
}

fn validate_auth_header(value: &str) -> Result<()> {
    HeaderValue::from_str(value).map(|_| ()).map_err(|_| {
        Error::Usage("--submit authorization header contains invalid characters".into())
    })
}

fn parse_token_file_query(query: &str) -> Result<Option<PathBuf>> {
    let mut token_file: Option<PathBuf> = None;
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "token-file" => {
                if token_file.is_some() {
                    return Err(Error::Usage(
                        "--submit: duplicate 'token-file' query parameter".into(),
                    ));
                }
                if v.is_empty() {
                    return Err(Error::Usage(
                        "--submit: 'token-file' query parameter cannot be empty".into(),
                    ));
                }
                token_file = Some(PathBuf::from(v.into_owned()));
            }
            other => {
                return Err(Error::Usage(format!(
                    "--submit: unknown query parameter '{other}'"
                )));
            }
        }
    }
    Ok(token_file)
}

fn build_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    let root_store = rustls::RootCertStore::from_iter(roots()?.iter().cloned());
    // Pin the crypto provider explicitly: the crate compiles with both `ring`
    // (legacy HTTP fetcher) and `aws-lc-rs` (ConnectRPC TLS), so
    // `ClientConfig::builder()` without an explicit provider panics.
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| Error::Protocol(format!("configuring TLS protocol versions: {e}")))?
    .with_root_certificates(root_store)
    .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// `endpoint` for a message about it before its credentials are stripped:
/// the userinfo of a URL that does not parse may still hold a password, and
/// an unencoded `/`, `?` or `#` in it ends no authority, so everything up to
/// the last `@` is left out.
fn shown(endpoint: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once(':') else {
        return endpoint.to_owned();
    };
    let slashes = rest.len() - rest.trim_start_matches(['/', '\\']).len();
    let (lead, rest) = rest.split_at(slashes);
    match rest.rfind('@') {
        Some(at) => format!("{scheme}:{lead}{}", &rest[at + 1..]),
        None => endpoint.to_owned(),
    }
}

/// Parses and validates a `--submit` endpoint (`http://`, `https://`, or
/// `unix://`), resolves authentication (`?token-file=`, URL userinfo, or
/// HTTPS-only `netrc-file`). It reads no CA roots: an `https://` endpoint
/// builds its TLS configuration when it connects (see
/// [`PreparedSubmit::check_tls`]).
pub fn prepare_submit_endpoint(endpoint: &str) -> Result<PreparedSubmit> {
    if let Some(rest) = endpoint
        .strip_prefix("unix://")
        .or_else(|| endpoint.strip_prefix("unix:"))
    {
        #[cfg(not(unix))]
        {
            let _ = rest;
            return Err(Error::Usage(
                "--submit unix:// is only supported on Unix platforms".into(),
            ));
        }
        #[cfg(unix)]
        {
            let (raw_path, query) = rest.split_once('?').unwrap_or((rest, ""));
            let decoded = percent_decode_str(raw_path).decode_utf8_lossy();
            if !decoded.starts_with('/') || decoded.len() == 1 {
                return Err(Error::Usage(format!(
                    "invalid --submit unix URI '{}': expected an absolute socket path (e.g. unix:///path/to.sock)",
                    shown(endpoint)
                )));
            }
            let authorization = match parse_token_file_query(query)? {
                Some(path) => Some(read_bearer_token(&path)?),
                None => None,
            };
            return Ok(PreparedSubmit {
                target: SubmitTarget::Unix(PathBuf::from(decoded.into_owned())),
                base_uri: Uri::from_static("http://localhost"),
                authorization,
            });
        }
    }

    let mut parsed = url::Url::parse(endpoint)
        .map_err(|e| Error::Usage(format!("invalid --submit URL '{}': {e}", shown(endpoint))))?;
    let scheme = parsed.scheme().to_string();
    if scheme != "http" && scheme != "https" {
        return Err(Error::Usage(format!(
            "unsupported --submit URI scheme '{scheme}': expected http, https, or unix"
        )));
    }
    if parsed.host_str().is_none() {
        return Err(Error::Usage(format!(
            "invalid --submit URL '{}': missing host",
            shown(endpoint)
        )));
    }
    if parsed.fragment().is_some() {
        return Err(Error::Usage(
            "invalid --submit URL: fragments are not allowed".into(),
        ));
    }

    let token_file = match parsed.query() {
        Some(q) => parse_token_file_query(q)?,
        None => None,
    };
    parsed.set_query(None);

    let has_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
    let authorization = if let Some(path) = token_file {
        if scheme == "http" {
            return Err(Error::Usage(
                "--submit: token-file requires https:// or unix://".into(),
            ));
        }
        if has_userinfo {
            return Err(Error::Usage(
                "--submit: cannot combine URL userinfo with token-file".into(),
            ));
        }
        Some(read_bearer_token(&path)?)
    } else if has_userinfo {
        let http_url = Url::parse(parsed.as_str()).map_err(Error::Usage)?;
        let header = http_url.basic().map(|(_, v)| v);
        if let Some(ref h) = header {
            validate_auth_header(h)?;
        }
        header
    } else {
        let header = netrc_authorization(parsed.as_str()).map(|(_, v)| v);
        if let Some(ref h) = header {
            validate_auth_header(h)?;
        }
        header
    };

    // Strip credentials before building URIs so userinfo never leaks into
    // transport metadata or error diagnostics.
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);

    let clean_str = parsed.as_str().trim_end_matches('/');
    let base_uri: Uri = clean_str
        .parse()
        .map_err(|e| Error::Usage(format!("invalid --submit base URI: {e}")))?;

    let authority = base_uri
        .authority()
        .ok_or_else(|| Error::Usage("invalid --submit URL: missing authority".into()))?;
    let connect_uri: Uri = format!("{scheme}://{authority}")
        .parse()
        .map_err(|e| Error::Usage(format!("invalid --submit connect URI: {e}")))?;

    let target = match scheme.as_str() {
        "http" => SubmitTarget::Http(connect_uri),
        "https" => SubmitTarget::Https(connect_uri),
        _ => unreachable!(),
    };

    Ok(PreparedSubmit {
        target,
        base_uri,
        authorization,
    })
}

async fn connect_transport(
    target: SubmitTarget,
    io_timeout: Duration,
) -> Result<SharedHttp2Connection> {
    let builder = Http2Connection::builder()
        .tcp_connect_timeout(io_timeout)
        .establishment_timeout(io_timeout)
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(10))
        .adaptive_window(true);

    let conn = match target {
        SubmitTarget::Http(uri) => builder.connect_plaintext(uri).await,
        SubmitTarget::Https(connect_uri) => {
            builder.connect_tls(connect_uri, build_tls_config()?).await
        }
        #[cfg(unix)]
        SubmitTarget::Unix(path) => {
            builder
                .connect_unix(path, Uri::from_static("http://localhost"))
                .await
        }
    }
    .map_err(|e| Error::Protocol(format!("Submit connect failed: {e}")))?;

    Ok(conn.shared(16))
}

struct WorkerInit {
    prepared: PreparedSubmit,
    io_timeout: Duration,
    state: LowerState,
    fingerprint: Vec<u8>,
    include_locations: bool,
    run_id: Option<Vec<u8>>,
}

/// Stateful per-stream submission driver owning the open ConnectRPC bidi
/// stream, emitter handle tables, and subgraph-negotiation sets.
struct SubmitSession {
    stream: SubmitStream,
    io_timeout: Duration,
    state: LowerState,
    include_locations: bool,
    emitter: EvalEmitter,
    next_wave_id: u64,
    negotiated: FxHashSet<StorePath>,
    pruned: FxHashSet<StorePath>,
    pending_drvs: FxHashMap<StorePath, Arc<Derivation>>,
    event_batch: Vec<EvalEvent>,
    event_batch_bytes: usize,
}

impl SubmitSession {
    fn new(
        stream: SubmitStream,
        io_timeout: Duration,
        state: LowerState,
        include_locations: bool,
        emitter: EvalEmitter,
    ) -> Self {
        Self {
            stream,
            io_timeout,
            state,
            include_locations,
            emitter,
            next_wave_id: 1,
            negotiated: FxHashSet::default(),
            pruned: FxHashSet::default(),
            pending_drvs: FxHashMap::default(),
            event_batch: Vec::new(),
            event_batch_bytes: 0,
        }
    }

    async fn run(
        mut self,
        mut rx: mpsc::Receiver<WorkerMsg>,
    ) -> Result<(SubmissionReceipt, EvalSummary)> {
        let mut batch: Vec<WorkerMsg> = Vec::with_capacity(SUBMIT_BATCH);
        let mut finished = false;

        while let Some(first) = rx.recv().await {
            batch.clear();
            batch.push(first);
            while batch.len() < SUBMIT_BATCH {
                match rx.try_recv() {
                    Ok(msg) => batch.push(msg),
                    Err(_) => break,
                }
            }

            let roots: Vec<StorePath> = batch
                .iter()
                .filter_map(|m| match m {
                    WorkerMsg::Target(t) => Some(t.drv_path.clone()),
                    WorkerMsg::Error(_) | WorkerMsg::Finish => None,
                })
                .collect();

            if !roots.is_empty() {
                self.negotiate_roots(&roots).await?;
            }

            for msg in batch.drain(..) {
                match msg {
                    WorkerMsg::Target(target) => self.emit_target(target).await?,
                    WorkerMsg::Error(err) => {
                        let frame = self.emitter.make_error(err);
                        self.queue_frame(frame).await?;
                    }
                    WorkerMsg::Finish => finished = true,
                }
            }

            self.flush_event_batch().await?;

            // Drop any derivations left unconsumed after partial cache hits
            // (an ancestor was pruned while a descendant was reported missing).
            self.pending_drvs.clear();
        }

        self.flush_event_batch().await?;
        // dropped without `finish`: what was queued is sent, and the tree it
        // was part of is not complete
        if !finished {
            self.emitter.set_run_failed();
        }
        let (summary_frame, summary) = self.emitter.make_summary();
        self.send_frame(summary_frame).await?;

        let receipt = finish_stream(&mut self.stream, self.io_timeout).await?;
        Ok((receipt, summary))
    }

    async fn emit_target(&mut self, target: EvalTarget) -> Result<()> {
        let attr_path = target.attr_path.clone();
        let mut stepper = self.emitter.start_target(target);
        loop {
            match stepper.next_frame(
                &mut self.emitter,
                &self.state,
                self.include_locations,
                Some(&self.pruned),
                Some(&mut self.pending_drvs),
            ) {
                Ok(Some(frame)) => self.queue_frame(frame).await?,
                Ok(None) => return Ok(()),
                Err(e) => {
                    // Lowering failure on one target emits a scoped non-fatal
                    // TargetError rather than aborting healthy siblings.
                    let err_frame = self.emitter.make_error(EvalError {
                        attr_path,
                        message: e.to_string(),
                        fatal: false,
                    });
                    return self.queue_frame(err_frame).await;
                }
            }
        }
    }

    async fn queue_frame(&mut self, frame: EvalEvent) -> Result<()> {
        let est = batched_len(&frame);
        if !self.event_batch.is_empty() && self.event_batch_bytes + est > MAX_EVENT_BATCH_BYTES {
            self.flush_event_batch().await?;
        }
        if self.event_batch.is_empty() {
            self.event_batch.reserve(MAX_EVENT_BATCH_LEN);
        }
        self.event_batch.push(frame);
        self.event_batch_bytes += est;
        if self.event_batch.len() >= MAX_EVENT_BATCH_LEN
            || self.event_batch_bytes >= MAX_EVENT_BATCH_BYTES
        {
            self.flush_event_batch().await?;
        }
        Ok(())
    }

    async fn flush_event_batch(&mut self) -> Result<()> {
        if self.event_batch.is_empty() {
            return Ok(());
        }
        self.event_batch_bytes = 0;
        if self.event_batch.len() == 1 {
            let frame = self.event_batch.pop().expect("non-empty batch");
            return self.send_frame(frame).await;
        }
        let events = mem::take(&mut self.event_batch);
        let req = SubmitRequest {
            message: Some(submit_request::Message::EventBatch(Box::new(EventBatch {
                events,
                ..Default::default()
            }))),
            ..Default::default()
        };
        self.send_request(req, "EventBatch").await
    }

    async fn send_request(&mut self, req: SubmitRequest, what: &str) -> Result<()> {
        send_request(&mut self.stream, req, self.io_timeout, what).await
    }

    async fn send_frame(&mut self, frame: EvalEvent) -> Result<()> {
        send_frame(&mut self.stream, frame, self.io_timeout).await
    }

    async fn recv_message(
        &mut self,
        expecting: &str,
    ) -> Result<Option<StreamMessage<SubmitResponse>>> {
        recv_message(&mut self.stream, self.io_timeout, expecting).await
    }

    /// Sends `digests` in chunked `OfferNodes` waves (`MAX_OFFER_DIGESTS` each)
    /// and returns the union of 20-byte digests requested by the server,
    /// reading directly from Buffa's zero-copy view.
    async fn offer_wave(
        &mut self,
        digests: &[[u8; DIGEST_LEN]],
    ) -> Result<FxHashSet<[u8; DIGEST_LEN]>> {
        self.flush_event_batch().await?;
        let mut missing = FxHashSet::default();
        if digests.is_empty() {
            return Ok(missing);
        }
        for chunk in digests.chunks(MAX_OFFER_DIGESTS) {
            let offered: FxHashSet<&[u8; DIGEST_LEN]> = chunk.iter().collect();
            let wave_id = self.next_wave_id;
            self.next_wave_id += 1;
            let req = SubmitRequest {
                message: Some(submit_request::Message::OfferNodes(Box::new(OfferNodes {
                    drv_digests: chunk.iter().map(|d| d.to_vec()).collect(),
                    wave_id,
                    ..Default::default()
                }))),
                ..Default::default()
            };
            self.send_request(req, "OfferNodes").await?;

            let reply = self.recv_message("RequestNodes").await?.ok_or_else(|| {
                Error::Protocol("Submit server closed stream before RequestNodes".into())
            })?;

            match reply.view().message.as_ref() {
                Some(submit_response::MessageView::RequestNodes(req_nodes)) => {
                    if req_nodes.wave_id != 0 && req_nodes.wave_id != wave_id {
                        return Err(Error::Protocol(format!(
                            "RequestNodes wave_id mismatch: expected {wave_id}, got {}",
                            req_nodes.wave_id
                        )));
                    }
                    missing.reserve(req_nodes.missing_drv_digests.len());
                    for raw in req_nodes.missing_drv_digests.iter() {
                        let arr: [u8; DIGEST_LEN] = (*raw).try_into().map_err(|_| {
                            Error::Protocol(format!(
                                "RequestNodes digest must be {DIGEST_LEN} bytes, got {}",
                                raw.len()
                            ))
                        })?;
                        // a digest another wave offered would mark that
                        // wave's node missing after its own reply said cached
                        if !offered.contains(&arr) {
                            return Err(Error::Protocol(format!(
                                "RequestNodes for wave {wave_id} asked for a digest it was not offered"
                            )));
                        }
                        missing.insert(arr);
                    }
                }
                other => {
                    return Err(Error::Protocol(format!(
                        "expected RequestNodes after OfferNodes, got {other:?}"
                    )));
                }
            }
        }
        Ok(missing)
    }

    /// Negotiates missing subgraphs for `roots` in up to `TOP_DOWN_LEVELS`
    /// waves before querying any remaining unvisited closure in chunked waves.
    /// Retained `Arc<Derivation>` handles for missing nodes are kept in
    /// `pending_drvs` for the current batch so `TargetStepper` reuses them
    /// without extra lock lookups.
    async fn negotiate_roots(&mut self, roots: &[StorePath]) -> Result<()> {
        let mut frontier: Vec<StorePath> = Vec::new();
        for root in roots {
            if !self.emitter.has_build(root) && self.negotiated.insert(root.clone()) {
                frontier.push(root.clone());
            }
        }

        let mut level = 0usize;
        while !frontier.is_empty() && level < TOP_DOWN_LEVELS {
            let digests = collect_digests(&frontier)?;
            let missing = self.offer_wave(&digests).await?;
            let mut next_frontier = Vec::new();
            for (path, digest) in frontier.into_iter().zip(digests) {
                if missing.contains(&digest) {
                    // Skip unreadable `.drv`s here rather than aborting the whole
                    // batch so `TargetStepper` emits a scoped `TargetError` for
                    // the affected target alone.
                    if let Ok(drv) = self.state.read_derivation_arc(&path) {
                        for dep in drv.input_drvs.keys() {
                            if !self.emitter.has_build(dep) && self.negotiated.insert(dep.clone()) {
                                next_frontier.push(dep.clone());
                            }
                        }
                        self.pending_drvs.insert(path, drv);
                    }
                } else {
                    self.state.evict_drv_payload(&path);
                    self.pruned.insert(path);
                }
            }
            frontier = next_frontier;
            level += 1;
        }

        // Past TOP_DOWN_LEVELS, collect the remaining unvisited closure and
        // query it in chunked OfferNodes waves so deep cold chains stay O(1) RTTs.
        if !frontier.is_empty() {
            let mut closure: Vec<StorePath> = Vec::new();
            let mut stack = frontier;
            while let Some(path) = stack.pop() {
                let Ok(drv) = self.state.read_derivation_arc(&path) else {
                    continue;
                };
                for dep in drv.input_drvs.keys() {
                    if !self.emitter.has_build(dep) && self.negotiated.insert(dep.clone()) {
                        stack.push(dep.clone());
                    }
                }
                self.pending_drvs.insert(path.clone(), drv);
                closure.push(path);
            }

            let digests = collect_digests(&closure)?;
            let missing = self.offer_wave(&digests).await?;
            // the server has these: a cached node the emitter never reaches,
            // below another cached one, releases its payload here
            for (path, digest) in closure.into_iter().zip(digests) {
                if !missing.contains(&digest) {
                    self.pending_drvs.remove(&path);
                    self.state.evict_drv_payload(&path);
                    self.pruned.insert(path);
                }
            }
        }

        Ok(())
    }
}

fn collect_digests(paths: &[StorePath]) -> Result<Vec<[u8; DIGEST_LEN]>> {
    paths.iter().map(|p| Ok(p.digest()?)).collect()
}

/// What `frame` adds to an `EventBatch`: its encoded size, a `PathFilter` or
/// a long `env` included, and the field tag and length in front of it.
fn batched_len(frame: &EvalEvent) -> usize {
    let len = frame.encoded_len() as usize;
    len + 1 + encoding::varint_len(len as u64)
}

fn run_worker(
    init: WorkerInit,
    rx: mpsc::Receiver<WorkerMsg>,
    ready_tx: std_mpsc::SyncSender<Result<()>>,
) -> Result<(SubmissionReceipt, EvalSummary)> {
    let rt = match Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            let err = Error::io("creating async runtime for --submit", e);
            let _ = ready_tx.send(Err(err));
            return Err(Error::Protocol("runtime init failed".into()));
        }
    };

    rt.block_on(async move {
        let WorkerInit {
            prepared:
                PreparedSubmit {
                    target,
                    base_uri,
                    authorization,
                },
            io_timeout,
            state,
            fingerprint,
            include_locations,
            run_id,
        } = init;

        let mut stream = match open_stream(target, base_uri, authorization, io_timeout).await {
            Ok(s) => s,
            Err(e) => {
                let what = e.to_string();
                let _ = ready_tx.send(Err(e));
                return Err(Error::Protocol(what));
            }
        };

        let mut emitter = EvalEmitter::with_capacity(state.drv_count());
        if let Some(id) = run_id {
            emitter.set_run(id, true);
        }
        let header = emitter.make_header(state.store_dir(), fingerprint);
        if let Err(e) = send_frame(&mut stream, header, io_timeout).await {
            let _ = ready_tx.send(Err(e));
            return Err(Error::Protocol("Submit header send failed".into()));
        }

        let _ = ready_tx.send(Ok(()));

        SubmitSession::new(stream, io_timeout, state, include_locations, emitter)
            .run(rx)
            .await
    })
}

/// Connects to the endpoint and opens one `Submit` stream.
async fn open_stream(
    target: SubmitTarget,
    base_uri: Uri,
    authorization: Option<String>,
    io_timeout: Duration,
) -> Result<SubmitStream> {
    let transport = match timeout(io_timeout, connect_transport(target, io_timeout)).await {
        Ok(t) => t?,
        Err(_) => {
            return Err(Error::Protocol(format!(
                "Submit connect timed out after {}ms",
                io_timeout.as_millis()
            )));
        }
    };
    let mut config = ClientConfig::new(base_uri).compress_requests("zstd");
    if let Some(auth) = authorization {
        config = config.with_default_header("authorization", auth);
    }
    let client = EvalSubmissionServiceClient::new(transport, config);
    match timeout(io_timeout, client.submit()).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(Error::Protocol(format!("Submit open failed: {e}"))),
        Err(_) => Err(Error::Protocol(format!(
            "Submit open timed out after {}ms",
            io_timeout.as_millis()
        ))),
    }
}

/// Half-closes a stream whose `EvalSummary` was sent, reads the server's
/// `SubmissionReceipt`, and then the clean end of the stream.
async fn finish_stream(
    stream: &mut SubmitStream,
    io_timeout: Duration,
) -> Result<SubmissionReceipt> {
    stream.close_send();
    let reply = recv_message(stream, io_timeout, "SubmissionReceipt")
        .await?
        .ok_or_else(|| {
            Error::Protocol("Submit server closed stream without SubmissionReceipt".into())
        })?;
    let receipt = match reply.view().message.as_ref() {
        Some(submit_response::MessageView::Receipt(r)) => SubmissionReceipt {
            accepted_source_nodes: r.accepted_source_nodes,
            accepted_build_nodes: r.accepted_build_nodes,
            pruned_nodes: r.pruned_nodes,
            accepted_targets: r.accepted_targets,
            ..Default::default()
        },
        other => {
            return Err(Error::Protocol(format!(
                "expected SubmissionReceipt after EvalSummary, got {other:?}"
            )));
        }
    };
    // Read until clean EOF so trailing END_STREAM server errors are never ignored.
    if let Some(extra) = recv_message(stream, io_timeout, "END_STREAM").await? {
        return Err(Error::Protocol(format!(
            "unexpected message after SubmissionReceipt: {:?}",
            extra.view().message
        )));
    }
    Ok(receipt)
}

/// Ends the multi-process run `run_id` on `endpoint`: one stream with the
/// run's id, no nodes, and a summary whose `tree_complete` is `complete`,
/// sent once every worker's own stream closed.
pub fn submit_run_end(
    endpoint: &str,
    fingerprint: Vec<u8>,
    run_id: Vec<u8>,
    complete: bool,
) -> Result<()> {
    let PreparedSubmit {
        target,
        base_uri,
        authorization,
    } = prepare_submit_endpoint(endpoint)?;
    let io_timeout = submit_io_timeout();
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::io("creating async runtime for --submit", e))?;
    rt.block_on(async move {
        let mut stream = open_stream(target, base_uri, authorization, io_timeout).await?;
        let mut emitter = EvalEmitter::new();
        emitter.set_run(run_id, false);
        if !complete {
            emitter.set_run_failed();
        }
        let header = emitter.make_header(store_dir(), fingerprint);
        send_frame(&mut stream, header, io_timeout).await?;
        let (summary, _) = emitter.make_summary();
        send_frame(&mut stream, summary, io_timeout).await?;
        finish_stream(&mut stream, io_timeout).await?;
        Ok(())
    })
}

async fn send_request(
    stream: &mut SubmitStream,
    req: SubmitRequest,
    io_timeout: Duration,
    what: &str,
) -> Result<()> {
    match timeout(io_timeout, stream.send(req)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(send_err)) => {
            // ConnectRPC's `BidiStream::send` returns a generic closed-stream
            // error when the server ended the stream with a status; poll
            // `message()` once to surface the server's real ConnectError.
            if let Ok(Err(server_err)) = timeout(Duration::from_secs(2), stream.message()).await {
                return Err(Error::Protocol(format!(
                    "Submit server error while sending {what}: {server_err}"
                )));
            }
            Err(Error::Protocol(format!(
                "Submit send {what} failed: {send_err}"
            )))
        }
        Err(_) => Err(Error::Protocol(format!(
            "Submit send {what} timed out after {}ms",
            io_timeout.as_millis()
        ))),
    }
}

async fn recv_message(
    stream: &mut SubmitStream,
    io_timeout: Duration,
    expecting: &str,
) -> Result<Option<StreamMessage<SubmitResponse>>> {
    match timeout(io_timeout, stream.message()).await {
        Ok(Ok(msg)) => Ok(msg),
        Ok(Err(e)) => Err(Error::Protocol(format!(
            "Submit error waiting for {expecting}: {e}"
        ))),
        Err(_) => Err(Error::Protocol(format!(
            "Submit timed out after {}ms waiting for {expecting}",
            io_timeout.as_millis()
        ))),
    }
}

async fn send_frame(
    stream: &mut SubmitStream,
    frame: EvalEvent,
    io_timeout: Duration,
) -> Result<()> {
    let req = SubmitRequest {
        message: Some(submit_request::Message::Event(Box::new(frame))),
        ..Default::default()
    };
    send_request(stream, req, io_timeout, "EvalEvent").await
}

#[cfg(test)]
mod tests {
    use buffa::MessageField;

    use super::super::pb::iets::eval::v1::{
        LocalPath, PathFilter, SourceNode, eval_event, source_node,
    };
    use super::*;

    /// A filtered tree's `PathFilter` is most of its `SourceNode`, and the
    /// batch is sized by it.
    #[test]
    fn a_batched_event_counts_its_path_filter() {
        let accepted_paths = (0..50_000)
            .map(|i| format!("dir/file-{i}").into_bytes())
            .collect();
        let frame = EvalEvent {
            event: Some(eval_event::Event::SourceNode(Box::new(SourceNode {
                origin: Some(source_node::Origin::LocalPath(Box::new(LocalPath {
                    path: b"/src".to_vec(),
                    filter: MessageField::some(PathFilter {
                        accepted_paths,
                        ..Default::default()
                    }),
                    ..Default::default()
                }))),
                ..Default::default()
            }))),
            ..Default::default()
        };
        let batch = EventBatch {
            events: vec![frame.clone()],
            ..Default::default()
        };
        assert_eq!(batched_len(&frame), batch.encoded_len() as usize);
        assert!(batched_len(&frame) > 500_000);
    }
}
