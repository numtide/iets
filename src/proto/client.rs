//! Bidirectional ConnectRPC client for `iets.eval.v1.EvalSubmissionService/Submit`.
//!
//! Runs its Tokio runtime on a dedicated I/O thread fed by a bounded async
//! channel (`tokio::sync::mpsc`) so HTTP/2 PING/WINDOW_UPDATE frames remain
//! live while Nix evaluation runs concurrently. Supports `http://`, `https://`,
//! and Unix domain sockets (`unix://`), Zstandard message compression via
//! ConnectRPC's built-in `zstd` provider, and authentication via
//! `?token-file=` (HTTPS or Unix socket), or URL userinfo or `netrc-file`
//! (HTTPS only: a credential over cleartext HTTP is readable on the path). Missing
//! subgraphs are negotiated in bounded top-down frontier waves
//! (`TOP_DOWN_LEVELS = 4` before chunked closure waves) and streamed
//! frame-by-frame via [`super::stream::TargetStepper`].

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::mem;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use buffa::encoding;
use connectrpc::client::{
    BidiStream, ClientConfig, ClientTransport, Http2Connection, SharedHttp2Connection,
};
use connectrpc::{HasMessageView, StreamMessage};
use hyper::Uri;
use hyper::header::HeaderValue;
use indexmap::IndexMap;
use percent_encoding::percent_decode_str;
use tokio::runtime::Builder;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::error::{Error, Result};
use crate::fetch::http::{Url, netrc_authorization};
use crate::fetch::roots::roots;
use crate::session;
use crate::store::drv::{Derivation, InputNode};
use crate::store::path::{StorePath, store_dir};
use crate::syntax::symbol::{FxBuild, FxHashMap, FxHashSet};

use super::lower::{DIGEST_LEN, LowerState, lower_pruned_outputs, static_offered_outputs};
use super::pb::iets::eval::v1::{
    EvalEvent, EvalSubmissionServiceClient, EvalSummary, EventBatch, OfferNodes, OfferedNode,
    SubmissionReceipt, SubmitRequest, SubmitResponse, submit_request, submit_response,
};
use super::stream::{
    EvalEmitter, EvalError, EvalTarget, NegotiationCache, PendingDrv, PrunedInfo, StreamMeta,
    field_len, source_refs,
};

type FxIndexMap<K, V> = IndexMap<K, V, FxBuild>;

/// Maximum targets batched into one frontier negotiation wave, matching
/// `src/jobs/instantiate.rs`.
const SUBMIT_BATCH: usize = 256;

/// Top-down frontier rounds before querying the remaining unvisited closure in
/// chunked batches. Four rounds prune cached base toolchains (`stdenv`,
/// compilers, system packages) several hops below changed roots without
/// parsing their closures, while keeping cold-graph overhead to 4 small RTTs.
const TOP_DOWN_LEVELS: usize = 4;

/// Maximum candidate entries (derivations or sources) per `OfferNodes` message.
const MAX_OFFER_NODES: usize = 16_384;

/// Uncompressed byte cap per `OfferNodes` message, well below ConnectRPC's
/// 4 MiB default message size limit. A single node above it travels alone.
const MAX_OFFER_BYTES: usize = 1024 * 1024;

/// Maximum `OfferNodes` waves pipelined in flight before draining replies.
const MAX_IN_FLIGHT_WAVES: usize = 8;

/// Maximum `EvalEvent`s grouped into one `EventBatch` frame on `Submit`.
/// Batching lets ConnectRPC's per-message zstd compression exploit repetition
/// across derivations (e.g. shared env vars and store paths).
const MAX_EVENT_BATCH_LEN: usize = 512;

/// Uncompressed byte cap per `EventBatch` frame, well below ConnectRPC's
/// 4 MiB default message size limit. An event above it travels alone.
const MAX_EVENT_BATCH_BYTES: usize = 2 * 1024 * 1024;

/// The largest `SubmitRequest`, uncompressed: ConnectRPC's default message
/// limit, which a receiver applies after decompression. A node whose event
/// alone is larger is its target's `TargetError` and is not sent
/// (`EvalEmitter::limit_event_bytes`), so one large `toFile` or flat source
/// fails its own targets and not the stream; a `TargetError` that large is
/// cut to fit instead. A derivation whose offer alone is larger is not
/// offered (`SubmitSession::offer_candidates`).
const MAX_SUBMIT_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// Default per-RPC-operation I/O timeout (overridable via
/// `IETS_SUBMIT_TIMEOUT_MS`).
const DEFAULT_SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Stack size for the background submission worker thread.
const WORKER_STACK_BYTES: usize = 16 << 20;

/// Output demand accumulated for one candidate derivation in the current
/// negotiation batch.
#[derive(Clone, Debug, PartialEq, Eq)]
enum OutputDemand {
    /// Every declared output is demanded (such as an unfiltered root target).
    All,
    /// Only these specific output names are demanded so far in this batch.
    Some(BTreeSet<String>),
}

impl OutputDemand {
    fn from_target_outputs(outputs: &[String]) -> Self {
        if outputs.is_empty() {
            Self::All
        } else {
            Self::Some(outputs.iter().cloned().collect())
        }
    }

    fn from_input_node(node: &InputNode) -> Self {
        let mut names = BTreeSet::new();
        for out in &node.outputs {
            names.insert(out.clone());
        }
        for parent_out in node.children.keys() {
            names.insert(parent_out.clone());
        }
        if names.is_empty() {
            Self::All
        } else {
            Self::Some(names)
        }
    }

    /// Merges `other` into `self`, returning `true` when demand expanded.
    fn merge_changed(&mut self, other: &Self) -> bool {
        match (self, other) {
            (Self::All, _) => false,
            (s @ Self::Some(_), Self::All) => {
                *s = Self::All;
                true
            }
            (Self::Some(a), Self::Some(b)) => {
                let mut changed = false;
                for name in b {
                    if a.insert(name.clone()) {
                        changed = true;
                    }
                }
                changed
            }
        }
    }

    /// Encodes demand for `OfferedNode.demanded_outputs`: empty when every
    /// declared output is demanded (avoiding redundant strings on single-output
    /// derivations and unfiltered roots).
    fn to_proto(&self, drv: Option<&Derivation>) -> Vec<String> {
        match self {
            Self::All => Vec::new(),
            Self::Some(set) => {
                if drv.is_some_and(|d| {
                    !d.outputs.is_empty() && d.outputs.keys().all(|k| set.contains(k))
                }) {
                    Vec::new()
                } else {
                    set.iter().cloned().collect()
                }
            }
        }
    }
}

/// Derivation and source digests: what one wave offered, or what the replies
/// asked for.
#[derive(Default)]
struct DigestSets {
    drvs: FxHashSet<[u8; DIGEST_LEN]>,
    sources: FxHashSet<[u8; DIGEST_LEN]>,
}

/// One candidate derivation of a negotiation wave; `drv` is `None` when its
/// `.drv` cannot be read, which `TargetStepper` reports for its target alone.
struct Candidate {
    path: StorePath,
    digest: [u8; DIGEST_LEN],
    demand: OutputDemand,
    drv: Option<Arc<Derivation>>,
}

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
}

/// Handle to a background ConnectRPC `Submit` worker thread, joined on drop.
/// Each call blocks its thread, inside a Tokio runtime too (where it waits
/// on a thread of its own rather than panic): an async caller runs the whole
/// submission, drop included, in `tokio::task::spawn_blocking`.
pub struct EvalSubmitter {
    tx: Option<mpsc::Sender<WorkerMsg>>,
    handle: Option<JoinHandle<Result<(SubmissionReceipt, EvalSummary)>>>,
    /// Set by [`EvalSubmitter::finish`] before the channel closes: a channel
    /// that closes without it was dropped part way, and the stream says so.
    /// Out of band, as a send would block, and panic inside a Tokio task.
    finished: Arc<AtomicBool>,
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
        meta: StreamMeta,
        include_locations: bool,
    ) -> Result<Self> {
        Self::start_with(endpoint, state, meta, include_locations, None)
    }

    /// [`Self::start`] for one worker's share of the multi-process run
    /// `run_id` (`EvalSummary.part`).
    pub fn start_part(
        endpoint: &str,
        state: LowerState,
        meta: StreamMeta,
        include_locations: bool,
        run_id: Vec<u8>,
    ) -> Result<Self> {
        Self::start_with(endpoint, state, meta, include_locations, Some(run_id))
    }

    fn start_with(
        endpoint: &str,
        state: LowerState,
        meta: StreamMeta,
        include_locations: bool,
        run_id: Option<Vec<u8>>,
    ) -> Result<Self> {
        let io_timeout = submit_io_timeout();
        let prepared = prepare_submit_endpoint(endpoint)?;
        let (tx, rx) = mpsc::channel::<WorkerMsg>(SUBMIT_BATCH * 2);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
        let finished = Arc::new(AtomicBool::new(false));

        let init = WorkerInit {
            prepared,
            io_timeout,
            state,
            meta,
            include_locations,
            run_id,
            finished: finished.clone(),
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
                finished,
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
        if off_runtime(|| tx.blocking_send(msg).is_err()) {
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
        // before the channel closes, which the worker sees only after it
        self.finished.store(true, Ordering::Release);
        self.tx.take();
        match self.handle.take() {
            Some(h) => h
                .join()
                .map_err(|_| Error::Protocol("proto submitter thread panicked".into()))?,
            None => Err(Error::Protocol("proto submitter already finished".into())),
        }
    }
}

/// `f` where it may block: here, or on a thread of its own when this one
/// is in a Tokio runtime, whose `blocking_send` and `block_on` panic. The
/// caller waits for it either way; the submission worker has a runtime of
/// its own, so nothing it waits on runs on the caller's.
fn off_runtime<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if tokio::runtime::Handle::try_current().is_err() {
        return f();
    }
    thread::scope(|s| s.spawn(session::bind(f)).join()).unwrap_or_else(|p| panic::resume_unwind(p))
}

fn submit_io_timeout() -> Duration {
    env::var("IETS_SUBMIT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_SUBMIT_TIMEOUT)
}

/// What preparing an endpoint does with a `token-file`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Token {
    /// Reads it: the stream sends the header.
    Read,
    /// Checks that it is there and leaves it unread, for a check before the
    /// run (`crate::api::proto::validate_submit_endpoint`): a FIFO gives its
    /// token once, to the stream that opens it next.
    Check,
    /// [`Token::Check`] for a run of several streams (each worker's, and the
    /// one that ends the run), which each open it: it must be a regular
    /// file, since a FIFO would give its token to the first and leave the
    /// next one waiting.
    CheckReopened,
}

fn bearer_token(path: &Path, token: Token) -> Result<Option<String>> {
    let failed = |e| {
        Error::io(
            format!("reading --submit token-file '{}'", path.display()),
            e,
        )
    };
    match token {
        Token::Read => read_bearer_token(path).map(Some),
        Token::Check => fs::metadata(path).map(|_| None).map_err(failed),
        Token::CheckReopened => {
            if fs::metadata(path).map_err(failed)?.is_file() {
                return Ok(None);
            }
            Err(Error::Usage(format!(
                "--submit token-file '{}' is not a regular file: a run with --max-memory-size opens it once for each worker stream and once to end the run",
                path.display()
            )))
        }
    }
}

/// Reads W3C Trace Context `TRACEPARENT` from the session environment when
/// set to a non-empty valid HTTP header value.
fn submit_traceparent() -> Option<String> {
    let raw = session::Session::current().env.var("TRACEPARENT")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || HeaderValue::from_str(trimmed).is_err() {
        return None;
    }
    Some(trimmed.to_string())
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
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match form_decode(k).as_slice() {
            b"token-file" => {
                let v = form_decode(v);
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
                token_file = Some(decoded_path(v));
            }
            // the key is not shown: a password with an unencoded `?` can
            // parse as a query, and a URL that parses is never redacted
            _ => {
                return Err(Error::Usage(
                    "--submit: unknown query parameter (only 'token-file' is accepted)".into(),
                ));
            }
        }
    }
    Ok(token_file)
}

/// A form-encoded query component as `form_urlencoded::parse` decodes it,
/// `+` a space, but to bytes: its last step, to UTF-8, is lossy.
fn form_decode(s: &str) -> Vec<u8> {
    percent_decode_str(&s.replace('+', " ")).collect()
}

/// A path percent-decoded from a URL, its bytes kept: on Unix a byte that
/// is not UTF-8, such as `%FF`, names a file like any other.
fn decoded_path(bytes: Vec<u8>) -> PathBuf {
    #[cfg(unix)]
    let path = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(bytes);
    #[cfg(not(unix))]
    let path = String::from_utf8_lossy(&bytes).into_owned();
    PathBuf::from(path)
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
    prepare_endpoint(endpoint, Token::Read)
}

/// [`prepare_submit_endpoint`] that leaves a `token-file` unread: the run
/// reads it once, when it connects, before it sends anything. A run of
/// several streams (`reopened`) needs a token file each of them can read.
pub fn check_submit_endpoint(endpoint: &str, reopened: bool) -> Result<PreparedSubmit> {
    let token = if reopened {
        Token::CheckReopened
    } else {
        Token::Check
    };
    prepare_endpoint(endpoint, token)
}

fn prepare_endpoint(endpoint: &str, token: Token) -> Result<PreparedSubmit> {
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
            let decoded: Vec<u8> = percent_decode_str(raw_path).collect();
            if decoded.first() != Some(&b'/') || decoded.len() == 1 {
                return Err(Error::Usage(format!(
                    "invalid --submit unix URI '{}': expected an absolute socket path (e.g. unix:///path/to.sock)",
                    shown(endpoint)
                )));
            }
            let authorization = match parse_token_file_query(query)? {
                Some(path) => bearer_token(&path, token)?,
                None => None,
            };
            return Ok(PreparedSubmit {
                target: SubmitTarget::Unix(decoded_path(decoded)),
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
        bearer_token(&path, token)?
    } else if has_userinfo {
        // a Basic credential over cleartext HTTP is readable on the path
        if scheme == "http" {
            return Err(Error::Usage(
                "--submit: URL userinfo requires https://".into(),
            ));
        }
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
    meta: StreamMeta,
    include_locations: bool,
    run_id: Option<Vec<u8>>,
    finished: Arc<AtomicBool>,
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
    pruned: FxHashMap<StorePath, PrunedInfo>,
    negotiated_sources: FxHashSet<StorePath>,
    pruned_sources: FxHashSet<StorePath>,
    pending_drvs: FxHashMap<StorePath, PendingDrv>,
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
            pruned: FxHashMap::default(),
            negotiated_sources: FxHashSet::default(),
            pruned_sources: FxHashSet::default(),
            pending_drvs: FxHashMap::default(),
            event_batch: Vec::new(),
            event_batch_bytes: 0,
        }
    }

    async fn run(
        mut self,
        mut rx: mpsc::Receiver<WorkerMsg>,
        finished: &AtomicBool,
    ) -> Result<(SubmissionReceipt, EvalSummary)> {
        let mut batch: Vec<WorkerMsg> = Vec::with_capacity(SUBMIT_BATCH);

        while let Some(first) = rx.recv().await {
            batch.clear();
            batch.push(first);
            while batch.len() < SUBMIT_BATCH {
                match rx.try_recv() {
                    Ok(msg) => batch.push(msg),
                    Err(_) => break,
                }
            }

            let roots: Vec<(StorePath, OutputDemand)> = batch
                .iter()
                .filter_map(|m| match m {
                    WorkerMsg::Target(t) => Some((
                        t.drv_path.clone(),
                        OutputDemand::from_target_outputs(&t.outputs),
                    )),
                    WorkerMsg::Error(_) => None,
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
                }
            }

            self.flush_event_batch().await?;

            // Drop any derivations left unconsumed after partial cache hits
            // (an ancestor was pruned while a descendant was reported missing).
            self.pending_drvs.clear();
        }

        self.flush_event_batch().await?;
        // dropped without `finish`: what was queued is sent, and the tree it
        // was part of is not complete. `finish` sets the flag before it
        // closes the channel, so it is set once `recv` saw the close
        if !finished.load(Ordering::Acquire) {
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
            let cache = NegotiationCache {
                pruned_builds: &mut self.pruned,
                pruned_sources: &self.pruned_sources,
                pending_drvs: &mut self.pending_drvs,
            };
            match stepper.next_frame(
                &mut self.emitter,
                &self.state,
                self.include_locations,
                Some(cache),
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
        let est = field_len(&frame);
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

    /// Sends candidate derivations and source digests in chunked, pipelined
    /// `OfferNodes` waves (up to `MAX_IN_FLIGHT_WAVES` concurrent waves matched
    /// by non-zero `wave_id`) and returns the union of digests requested by the
    /// server.
    async fn offer_waves(
        &mut self,
        nodes: Vec<([u8; DIGEST_LEN], OfferedNode)>,
        sources: Vec<[u8; DIGEST_LEN]>,
    ) -> Result<DigestSets> {
        self.offer_waves_with_limits(nodes, sources, MAX_OFFER_NODES, MAX_OFFER_BYTES)
            .await
    }

    async fn offer_waves_with_limits(
        &mut self,
        nodes: Vec<([u8; DIGEST_LEN], OfferedNode)>,
        sources: Vec<[u8; DIGEST_LEN]>,
        max_nodes: usize,
        max_bytes: usize,
    ) -> Result<DigestSets> {
        self.flush_event_batch().await?;
        let mut missing = DigestSets::default();
        // one kind per wave: no caller offers both at once
        let node_waves = chunk(nodes, |(_, n)| field_len(n), max_nodes, max_bytes);
        let source_waves = chunk(sources, |_| DIGEST_LEN + 2, max_nodes, max_bytes);
        let waves = (node_waves.into_iter().map(|n| (n, Vec::new())))
            .chain(source_waves.into_iter().map(|s| (Vec::new(), s)));
        let mut in_flight: FxHashMap<u64, DigestSets> = FxHashMap::default();

        for (wave_nodes, wave_sources) in waves {
            while in_flight.len() >= MAX_IN_FLIGHT_WAVES {
                self.recv_offer_reply(&mut in_flight, &mut missing).await?;
            }
            let wave_id = self.next_wave_id;
            self.next_wave_id += 1;
            let offered = DigestSets {
                drvs: wave_nodes.iter().map(|(d, _)| *d).collect(),
                sources: wave_sources.iter().copied().collect(),
            };
            let req = SubmitRequest {
                message: Some(submit_request::Message::OfferNodes(Box::new(OfferNodes {
                    nodes: wave_nodes.into_iter().map(|(_, n)| n).collect(),
                    wave_id,
                    source_digests: wave_sources.iter().map(|d| d.to_vec()).collect(),
                    ..Default::default()
                }))),
                ..Default::default()
            };
            self.send_request(req, "OfferNodes").await?;
            in_flight.insert(wave_id, offered);
        }

        while !in_flight.is_empty() {
            self.recv_offer_reply(&mut in_flight, &mut missing).await?;
        }
        Ok(missing)
    }

    async fn recv_offer_reply(
        &mut self,
        in_flight: &mut FxHashMap<u64, DigestSets>,
        missing: &mut DigestSets,
    ) -> Result<()> {
        let reply = self.recv_message("RequestNodes").await?.ok_or_else(|| {
            Error::Protocol("Submit server closed stream before RequestNodes".into())
        })?;
        match reply.view().message.as_ref() {
            Some(submit_response::MessageView::RequestNodes(req_nodes)) => {
                let wave_id = req_nodes.wave_id;
                if wave_id == 0 {
                    return Err(Error::Protocol(
                        "RequestNodes wave_id must be non-zero".into(),
                    ));
                }
                let Some(offered) = in_flight.remove(&wave_id) else {
                    return Err(Error::Protocol(format!(
                        "RequestNodes wave_id {wave_id} does not match any in-flight wave"
                    )));
                };
                let drvs = req_nodes.missing_drv_digests.iter().copied();
                take_requested(
                    drvs,
                    &offered.drvs,
                    &mut missing.drvs,
                    "derivation",
                    wave_id,
                )?;
                let sources = req_nodes.missing_source_digests.iter().copied();
                take_requested(
                    sources,
                    &offered.sources,
                    &mut missing.sources,
                    "source",
                    wave_id,
                )
            }
            other => Err(Error::Protocol(format!(
                "expected RequestNodes after OfferNodes, got {other:?}"
            ))),
        }
    }

    /// Queues `path` into `target` unless it was emitted or offered already;
    /// `demand` is built only when it is needed. A node this batch pruned is
    /// offered again when a new edge demands an output it was not offered for.
    fn enqueue_candidate(
        &mut self,
        pruned_demands: &mut FxHashMap<StorePath, OutputDemand>,
        path: &StorePath,
        demand: impl FnOnce() -> OutputDemand,
        target: &mut FxIndexMap<StorePath, OutputDemand>,
    ) {
        if self.emitter.has_build(path) {
            return;
        }
        if let Some(existing) = target.get_mut(path) {
            existing.merge_changed(&demand());
            return;
        }
        if self.negotiated.insert(path.clone()) {
            target.insert(path.clone(), demand());
        } else if let Some(prev) = pruned_demands.get_mut(path)
            && prev.merge_changed(&demand())
        {
            // A deeper branch within the same batch demanded an additional
            // output of a pruned node; un-prune and re-offer with merged demand.
            self.pruned.remove(path);
            target.insert(path.clone(), prev.clone());
        }
    }

    /// Negotiates missing subgraphs for `roots` in up to `TOP_DOWN_LEVELS`
    /// waves before querying any remaining unvisited closure in pipelined
    /// chunked waves, followed by one source-digest wave for the missing
    /// derivations' input sources.
    async fn negotiate_roots(&mut self, roots: &[(StorePath, OutputDemand)]) -> Result<()> {
        // what this batch offered each node it pruned, so a diamond edge that
        // demands another output offers it again
        let mut pruned_demands = FxHashMap::default();
        let mut frontier: FxIndexMap<StorePath, OutputDemand> = FxIndexMap::default();
        for (root, demand) in roots {
            self.enqueue_candidate(&mut pruned_demands, root, || demand.clone(), &mut frontier);
        }

        for _ in 0..TOP_DOWN_LEVELS {
            if frontier.is_empty() {
                break;
            }
            let mut candidates = Vec::with_capacity(frontier.len());
            for (path, demand) in mem::take(&mut frontier) {
                // Skip unreadable `.drv`s here rather than aborting the whole
                // batch so `TargetStepper` emits a scoped `TargetError` for
                // the affected target alone.
                let drv = self.state.read_derivation_arc(&path).ok();
                candidates.push(Candidate {
                    digest: path.digest()?,
                    path,
                    demand,
                    drv,
                });
            }
            self.offer_candidates(candidates, &mut pruned_demands, Some(&mut frontier))
                .await?;
        }

        // Past TOP_DOWN_LEVELS, collect the remaining unvisited closure and
        // query it in pipelined chunked OfferNodes waves so deep cold chains
        // stay O(1) RTTs. The worklist holds every node found, read or not,
        // so a second parent's demand merges into a node still queued.
        if !frontier.is_empty() {
            let mut closure = frontier;
            let mut drvs: Vec<Option<Arc<Derivation>>> = Vec::with_capacity(closure.len());
            while let Some((path, _)) = closure.get_index(drvs.len()) {
                let drv = self.state.read_derivation_arc(path).ok();
                if let Some(drv) = &drv {
                    for (dep, node) in &drv.input_drvs {
                        self.enqueue_candidate(
                            &mut pruned_demands,
                            dep,
                            || OutputDemand::from_input_node(node),
                            &mut closure,
                        );
                    }
                }
                drvs.push(drv);
            }
            let mut candidates = Vec::with_capacity(closure.len());
            for ((path, demand), drv) in closure.into_iter().zip(drvs) {
                // an unreadable `.drv` past the top-down levels is not offered
                if let Some(drv) = drv {
                    candidates.push(Candidate {
                        digest: path.digest()?,
                        path,
                        demand,
                        drv: Some(drv),
                    });
                }
            }
            self.offer_candidates(candidates, &mut pruned_demands, None)
                .await?;
        }

        // Now that all diamond demands in this batch are settled, evict
        // retained Derivation payloads for every surviving pruned node.
        for path in pruned_demands.keys() {
            if self.pruned.contains_key(path) {
                self.state.evict_drv_payload(path);
            }
        }

        // Offer candidate SourceNode digests referenced by missing derivations
        // so already-cached sources emit zero-byte StoreReference stubs.
        self.negotiate_pending_sources().await
    }

    /// Offers `candidates` and settles each one: a missing node is kept for
    /// emission, with its dependencies queued into `next` when given; a cached
    /// one is pruned with what its `PrunedNode` carries. One whose offer alone
    /// is larger than a message is not offered, and is missing: the receiver
    /// would refuse the stream for it, and lowered, its node is its target's
    /// error alone (`EvalEmitter::limit_event_bytes`).
    async fn offer_candidates(
        &mut self,
        candidates: Vec<Candidate>,
        pruned_demands: &mut FxHashMap<StorePath, OutputDemand>,
        mut next: Option<&mut FxIndexMap<StorePath, OutputDemand>>,
    ) -> Result<()> {
        let hdms = self
            .state
            .uniform_modulo_digests_batch(candidates.iter().map(|c| (&c.path, c.drv.as_deref())));
        let mut offered = Vec::with_capacity(candidates.len());
        let mut unoffered = Vec::new();
        for (c, hdm) in candidates.iter().zip(&hdms) {
            let node = OfferedNode {
                drv_digest: c.digest.to_vec(),
                hash_derivation_modulo: hdm.clone().unwrap_or_default(),
                outputs: (c.drv.as_deref().map(static_offered_outputs))
                    .transpose()?
                    .unwrap_or_default(),
                demanded_outputs: c.demand.to_proto(c.drv.as_deref()),
                ..Default::default()
            };
            if offer_len(&node) > MAX_SUBMIT_MESSAGE_BYTES {
                unoffered.push(c.digest);
            } else {
                offered.push((c.digest, node));
            }
        }
        let mut missing = self.offer_waves(offered, Vec::new()).await?;
        missing.drvs.extend(unoffered);

        // every prune of the wave is in before a missing node's dependencies
        // are queued: one that needs another output of a node this wave
        // pruned offers that node again, whichever came first in the wave
        let mut kept = Vec::new();
        for (c, hdm) in candidates.into_iter().zip(hdms) {
            if missing.drvs.contains(&c.digest) {
                pruned_demands.remove(&c.path);
                if let Some(drv) = c.drv {
                    kept.push((c.path, drv, hdm));
                }
            } else {
                let outputs = (c.drv.as_deref().map(lower_pruned_outputs))
                    .transpose()?
                    .unwrap_or_default();
                self.pruned.insert(
                    c.path.clone(),
                    PrunedInfo {
                        hash_derivation_modulo: hdm,
                        outputs,
                    },
                );
                pruned_demands.insert(c.path, c.demand);
            }
        }
        for (path, drv, hash_derivation_modulo) in kept {
            if let Some(next) = next.as_deref_mut() {
                for (dep, node) in &drv.input_drvs {
                    self.enqueue_candidate(
                        pruned_demands,
                        dep,
                        || OutputDemand::from_input_node(node),
                        next,
                    );
                }
            }
            self.pending_drvs.insert(
                path,
                PendingDrv {
                    drv,
                    hash_derivation_modulo,
                },
            );
        }
        Ok(())
    }

    async fn negotiate_pending_sources(&mut self) -> Result<()> {
        let mut walk_stack: Vec<StorePath> = Vec::new();
        for pending in self.pending_drvs.values() {
            for src in &pending.drv.input_srcs {
                if !self.emitter.has_source(src) && self.negotiated_sources.insert(src.clone()) {
                    walk_stack.push(src.clone());
                }
            }
        }
        let mut sources: Vec<([u8; DIGEST_LEN], StorePath)> = Vec::new();
        while let Some(path) = walk_stack.pop() {
            // the refs `TargetStepper` makes source nodes of, a `.drv`
            // source's included; one it cannot read is its target's error
            if let Ok((_, refs, _)) = source_refs(&self.state, &path) {
                for r in refs {
                    if !self.emitter.has_source(&r) && self.negotiated_sources.insert(r.clone()) {
                        walk_stack.push(r);
                    }
                }
            }
            sources.push((path.digest()?, path));
        }
        if sources.is_empty() {
            return Ok(());
        }
        let digests = sources.iter().map(|(d, _)| *d).collect();
        let missing = self.offer_waves(Vec::new(), digests).await?;
        for (digest, path) in sources {
            if !missing.sources.contains(&digest) {
                self.pruned_sources.insert(path);
            }
        }
        Ok(())
    }
}

/// Adds the `kind` digests a `RequestNodes` reply asks for to `into`. Each
/// must be one that wave `wave_id` offered.
fn take_requested<'a>(
    raws: impl IntoIterator<Item = &'a [u8]>,
    offered: &FxHashSet<[u8; DIGEST_LEN]>,
    into: &mut FxHashSet<[u8; DIGEST_LEN]>,
    kind: &str,
    wave_id: u64,
) -> Result<()> {
    for raw in raws {
        let Some(digest) = <[u8; DIGEST_LEN]>::try_from(raw)
            .ok()
            .filter(|d| offered.contains(d))
        else {
            return Err(Error::Protocol(format!(
                "RequestNodes for wave {wave_id} asked for a {kind} digest it was not offered"
            )));
        };
        into.insert(digest);
    }
    Ok(())
}

/// The size of a `SubmitRequest` that offers `node` alone: its `nodes` entry
/// and the widest `wave_id` in `OfferNodes`, in the request's `offer_nodes`.
fn offer_len(node: &OfferedNode) -> usize {
    let offer = field_len(node) + 1 + encoding::varint_len(u64::MAX);
    offer + 1 + encoding::varint_len(offer as u64)
}

/// Splits `items` into waves of at most `max_items` entries and `max_bytes`
/// encoded bytes; an item above `max_bytes` travels alone.
fn chunk<T>(
    items: Vec<T>,
    len: impl Fn(&T) -> usize,
    max_items: usize,
    max_bytes: usize,
) -> Vec<Vec<T>> {
    let (max_items, max_bytes) = (max_items.max(1), max_bytes.max(1));
    let mut waves = Vec::new();
    let mut cur = Vec::new();
    let mut cur_bytes = 0usize;
    for item in items {
        let est = len(&item);
        if !cur.is_empty() && (cur.len() >= max_items || cur_bytes + est > max_bytes) {
            waves.push(mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur_bytes += est;
        cur.push(item);
    }
    if !cur.is_empty() {
        waves.push(cur);
    }
    waves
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
            meta,
            include_locations,
            run_id,
            finished,
        } = init;

        let mut emitter = EvalEmitter::with_capacity(state.drv_count());
        emitter.limit_event_bytes(MAX_SUBMIT_MESSAGE_BYTES);
        if let Some(id) = run_id {
            emitter.set_run_part(id);
        }
        let header = emitter.make_header(state.store_dir(), meta);
        let opened = match check_header(&header) {
            Ok(()) => open_stream(target, base_uri, authorization, io_timeout).await,
            Err(e) => Err(e),
        };
        let mut stream = match opened {
            Ok(s) => s,
            Err(e) => {
                let what = e.to_string();
                let _ = ready_tx.send(Err(e));
                return Err(Error::Protocol(what));
            }
        };
        if let Err(e) = send_frame(&mut stream, header, io_timeout).await {
            let _ = ready_tx.send(Err(e));
            return Err(Error::Protocol("Submit header send failed".into()));
        }

        let _ = ready_tx.send(Ok(()));

        SubmitSession::new(stream, io_timeout, state, include_locations, emitter)
            .run(rx, &finished)
            .await
    })
}

/// Refuses a `StreamHeader` larger than one message before the stream
/// opens: a receiver would refuse the whole stream for it. Only a library
/// caller's `StreamMeta` can make it that large.
fn check_header(header: &EvalEvent) -> Result<()> {
    let len = field_len(header);
    if len > MAX_SUBMIT_MESSAGE_BYTES {
        return Err(Error::Usage(format!(
            "--submit: the stream header is {len} bytes, more than the {MAX_SUBMIT_MESSAGE_BYTES} one message carries"
        )));
    }
    Ok(())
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
    if let Some(traceparent) = submit_traceparent() {
        config = config.with_default_header("traceparent", traceparent);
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
/// run's id, no nodes, and a summary whose `tree_complete` is `complete` and
/// `expected_part_count` reports the completed worker part streams, sent once
/// every worker's own stream closed. It blocks its thread until the stream
/// closed, as [`EvalSubmitter`] does, on a thread of its own inside a Tokio
/// runtime.
pub fn submit_run_end(
    endpoint: &str,
    meta: StreamMeta,
    run_id: Vec<u8>,
    expected_part_count: u32,
    complete: bool,
) -> Result<()> {
    off_runtime(|| run_end(endpoint, meta, run_id, expected_part_count, complete))
}

fn run_end(
    endpoint: &str,
    meta: StreamMeta,
    run_id: Vec<u8>,
    expected_part_count: u32,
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
    let mut emitter = EvalEmitter::new();
    emitter.set_run_close(run_id, expected_part_count);
    if !complete {
        emitter.set_run_failed();
    }
    let header = emitter.make_header(store_dir(), meta);
    check_header(&header)?;
    rt.block_on(async move {
        let mut stream = open_stream(target, base_uri, authorization, io_timeout).await?;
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
    use std::future::Future;
    use std::result;
    use std::sync::Mutex;
    use std::time::Instant;

    use buffa::view::MessageView;
    use buffa::{Message, MessageField};
    use connectrpc::server::Server;
    use connectrpc::{
        ConnectError, InboundStream, RequestContext, Response, Router, ServiceResult, ServiceStream,
    };
    use tokio::sync::oneshot;
    use tokio_stream::StreamExt;
    use tokio_stream::wrappers::ReceiverStream;

    use crate::api::value::Eval;
    use crate::env::Env;
    use crate::eval::Evaluator;
    use crate::session::Session;

    use super::super::pb::iets::eval::v1::{
        EvalSubmissionService, EvalSubmissionServiceExt, LocalPath, PathFilter, RequestNodes,
        SourceNode, eval_event, source_node,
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
        assert_eq!(field_len(&frame), batch.encoded_len() as usize);
        assert!(field_len(&frame) > 500_000);
    }

    #[test]
    fn traceparent_reads_valid_header_and_ignores_unset_or_invalid() {
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let cases: [(Option<String>, Option<&str>); 4] = [
            (None, None),
            (Some("   ".into()), None),
            (Some("00-abc\r\nx-injected: 1".into()), None),
            (Some(format!(" {tp}\n")), Some(tp)),
        ];
        for (value, want) in cases {
            let env = match &value {
                Some(v) => Env::isolated().with([("TRACEPARENT", v.as_str())]),
                None => Env::isolated(),
            };
            let session = Session::with_env(env);
            let _g = session.enter();
            assert_eq!(submit_traceparent().as_deref(), want, "{value:?}");
        }
    }

    /// A socket path and a token file path keep the byte `%FF` names, which
    /// is not UTF-8; in the query a `+` is a space.
    #[cfg(unix)]
    #[test]
    fn percent_decoded_paths_keep_their_bytes() {
        let want = |b: &[u8]| {
            PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b))
        };
        let token = parse_token_file_query("token-file=%2Ftmp%2Fa+b%FF").unwrap();
        assert_eq!(token, Some(want(b"/tmp/a b\xff")));
        let prepared = prepare_submit_endpoint("unix:///tmp/s%FF.sock").unwrap();
        let SubmitTarget::Unix(path) = prepared.target else {
            panic!("not a unix:// target");
        };
        assert_eq!(path, want(b"/tmp/s\xff.sock"));
    }

    /// A session on a mock server serving `router`, and its shutdown.
    async fn mock_session(router: Router, ev: &Evaluator) -> (SubmitSession, oneshot::Sender<()>) {
        let (sh_tx, sh_rx) = oneshot::channel::<()>();
        let bound = Server::bind("127.0.0.1:0").await.unwrap();
        let addr = bound.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = bound
                .serve_with_graceful_shutdown(router, async {
                    let _ = sh_rx.await;
                })
                .await;
        });
        let prepared = prepare_submit_endpoint(&format!("http://{addr}")).unwrap();
        let timeout = Duration::from_secs(5);
        let stream = open_stream(
            prepared.target,
            prepared.base_uri,
            prepared.authorization,
            timeout,
        )
        .await
        .unwrap();
        let state = LowerState::from_evaluator(ev);
        let session = SubmitSession::new(stream, timeout, state, false, EvalEmitter::new());
        (session, sh_tx)
    }

    /// A cache that has the `out` output of every derivation and nothing
    /// else: a node offered for `out` alone is there, any other is missing.
    struct OutOnlyMock;

    impl EvalSubmissionService for OutOnlyMock {
        #[allow(refining_impl_trait)]
        async fn submit(
            &self,
            _ctx: RequestContext,
            mut requests: InboundStream<SubmitRequest>,
        ) -> ServiceResult<ServiceStream<SubmitResponse>> {
            let (tx, rx) = mpsc::channel::<result::Result<SubmitResponse, ConnectError>>(16);
            tokio::spawn(async move {
                while let Some(Ok(item)) = requests.next().await {
                    let req = item.view().to_owned_message().unwrap();
                    let Some(submit_request::Message::OfferNodes(offer)) = req.message else {
                        continue;
                    };
                    let missing_drv_digests = (offer.nodes.iter())
                        .filter(|n| n.demanded_outputs != ["out"])
                        .map(|n| n.drv_digest.clone())
                        .collect();
                    let reply = SubmitResponse {
                        message: Some(submit_response::Message::RequestNodes(Box::new(
                            RequestNodes {
                                missing_drv_digests,
                                missing_source_digests: offer.source_digests,
                                wave_id: offer.wave_id,
                                ..Default::default()
                            },
                        ))),
                        ..Default::default()
                    };
                    if tx.send(Ok(reply)).await.is_err() {
                        return;
                    }
                }
            });
            Response::stream_ok(ReceiverStream::new(rx))
        }
    }

    /// Records every request of a stream, and answers none.
    struct RecordingMock(Arc<Mutex<Vec<SubmitRequest>>>);

    impl EvalSubmissionService for RecordingMock {
        fn submit(
            &self,
            _ctx: RequestContext,
            mut requests: InboundStream<SubmitRequest>,
        ) -> impl Future<
            Output = ServiceResult<
                ServiceStream<impl connectrpc::Encodable<SubmitResponse> + Send + use<>>,
            >,
        > + Send {
            let seen = Arc::clone(&self.0);
            async move {
                let (tx, rx) = mpsc::channel::<result::Result<SubmitResponse, ConnectError>>(16);
                tokio::spawn(async move {
                    // the response stays open while requests come
                    let _tx = tx;
                    while let Some(Ok(item)) = requests.next().await {
                        seen.lock()
                            .unwrap()
                            .push(item.view().to_owned_message().unwrap());
                    }
                });
                Response::stream_ok(ReceiverStream::new(rx))
            }
        }
    }

    /// Filtered sources are batched by their size, `PathFilter` included: a
    /// batch goes before the next event would take it over the byte budget,
    /// and the events keep their order across batches.
    #[test]
    fn filtered_sources_batch_within_the_byte_budget_in_order() {
        let frame = |handle: u32| EvalEvent {
            seq: handle.into(),
            event: Some(eval_event::Event::SourceNode(Box::new(SourceNode {
                handle,
                origin: Some(source_node::Origin::LocalPath(Box::new(LocalPath {
                    path: b"/src".to_vec(),
                    filter: MessageField::some(PathFilter {
                        accepted_paths: (0..30_000)
                            .map(|i| format!("dir/file-{i:05}").into_bytes())
                            .collect(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))),
                ..Default::default()
            }))),
            ..Default::default()
        };
        let frames: Vec<EvalEvent> = (1..=12).map(frame).collect();
        let each = field_len(&frames[0]);
        assert!(each * 2 < MAX_EVENT_BATCH_BYTES && each * 12 > MAX_EVENT_BATCH_BYTES);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let ev = Evaluator::new();
        let events = |r: &SubmitRequest| match &r.message {
            Some(submit_request::Message::EventBatch(b)) => b.events.clone(),
            Some(submit_request::Message::Event(e)) => vec![(**e).clone()],
            _ => Vec::new(),
        };
        rt.block_on(async {
            let router = Arc::new(RecordingMock(Arc::clone(&seen))).register(Router::new());
            let (mut session, sh_tx) = mock_session(router, &ev).await;
            for f in frames {
                session.queue_frame(f).await.unwrap();
            }
            session.flush_event_batch().await.unwrap();
            let arrived =
                || -> usize { seen.lock().unwrap().iter().map(|r| events(r).len()).sum() };
            let deadline = Instant::now() + Duration::from_secs(30);
            while arrived() < 12 {
                assert!(Instant::now() < deadline, "an event is missing");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let _ = sh_tx.send(());
        });
        let requests = seen.lock().unwrap().clone();
        assert!(requests.len() > 1, "one request");
        let mut handles = Vec::new();
        for (i, r) in requests.iter().enumerate() {
            let batch = events(r);
            let bytes: usize = batch.iter().map(field_len).sum();
            assert!(bytes <= MAX_EVENT_BATCH_BYTES, "{bytes}");
            // a batch that is not the last could not take one more
            if i + 1 < requests.len() {
                assert!(bytes + each > MAX_EVENT_BATCH_BYTES, "{bytes}");
            }
            for e in batch {
                let Some(eval_event::Event::SourceNode(s)) = e.event else {
                    panic!("not a source");
                };
                handles.push(s.handle);
            }
        }
        assert_eq!(handles, (1..=12).collect::<Vec<u32>>());
    }

    /// One wave offers `a` for `out`, which the cache has, and `b`, which it
    /// lacks and which needs `a.dev`: `a` is offered again for both outputs
    /// and kept, in either order of the two in the wave.
    #[test]
    fn a_node_pruned_by_its_own_wave_is_offered_again_for_another_output() {
        let mut ev = Evaluator::new();
        let paths = {
            let mut e = Eval::new(&mut ev);
            let v = e
                .eval_expr(
                    r#"
                    let
                      a = derivation {
                        name = "a"; system = "x86_64-linux"; builder = "/bin/sh";
                        outputs = [ "out" "dev" ];
                      };
                      b = derivation {
                        name = "b"; system = "x86_64-linux"; builder = "/bin/sh";
                        args = [ a.dev ];
                      };
                    in "${b.drvPath} ${a.drvPath}"
                    "#,
                    b"/",
                )
                .and_then(|v| e.force(v))
                .unwrap();
            String::from_utf8(v.as_bytes().unwrap().to_vec()).unwrap()
        };
        let (b, a) = paths.split_once(' ').unwrap();
        let (a, b) = (StorePath::parse(a).unwrap(), StorePath::parse(b).unwrap());
        let out_only = OutputDemand::Some(["out".to_string()].into());
        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        for roots in [
            [
                (b.clone(), OutputDemand::All),
                (a.clone(), out_only.clone()),
            ],
            [
                (a.clone(), out_only.clone()),
                (b.clone(), OutputDemand::All),
            ],
        ] {
            rt.block_on(async {
                let router = Arc::new(OutOnlyMock).register(Router::new());
                let (mut session, sh_tx) = mock_session(router, &ev).await;
                session.negotiate_roots(&roots).await.unwrap();
                assert!(!session.pruned.contains_key(&a), "{roots:?}");
                assert!(session.pending_drvs.contains_key(&a), "{roots:?}");
                assert!(session.pending_drvs.contains_key(&b), "{roots:?}");
                let _ = sh_tx.send(());
            });
        }
    }

    #[test]
    fn pipelined_offer_waves_match_out_of_order_replies_by_wave_id() {
        enum ReplyMode {
            /// Buffer two OfferNodes waves and answer wave 2 before wave 1.
            ReverseTwo,
            /// Reply with wave_id = 0, which the client must reject.
            ZeroWaveId,
        }

        struct PipelineMock {
            mode: ReplyMode,
        }

        impl EvalSubmissionService for PipelineMock {
            fn submit(
                &self,
                _ctx: RequestContext,
                mut requests: InboundStream<SubmitRequest>,
            ) -> impl Future<
                Output = ServiceResult<
                    ServiceStream<impl connectrpc::Encodable<SubmitResponse> + Send + use<>>,
                >,
            > + Send {
                let reverse = matches!(self.mode, ReplyMode::ReverseTwo);
                async move {
                    let (tx, rx) =
                        mpsc::channel::<result::Result<SubmitResponse, ConnectError>>(16);
                    tokio::spawn(async move {
                        let mut buffered: Vec<OfferNodes> = Vec::new();
                        while let Some(Ok(item)) = requests.next().await {
                            let req = item.view().to_owned_message().unwrap();
                            if let Some(submit_request::Message::OfferNodes(offer)) = req.message {
                                if !reverse {
                                    let _ = tx
                                        .send(Ok(SubmitResponse {
                                            message: Some(submit_response::Message::RequestNodes(
                                                Box::new(RequestNodes {
                                                    wave_id: 0,
                                                    ..Default::default()
                                                }),
                                            )),
                                            ..Default::default()
                                        }))
                                        .await;
                                    continue;
                                }
                                buffered.push(*offer);
                                if buffered.len() == 2 {
                                    // Answer wave 2 before wave 1, requesting the first
                                    // derivation/source from each wave.
                                    for w in buffered.drain(..).rev() {
                                        let missing_drv = w
                                            .nodes
                                            .first()
                                            .map(|n| vec![n.drv_digest.clone()])
                                            .unwrap_or_default();
                                        let missing_src = w
                                            .source_digests
                                            .first()
                                            .map(|s| vec![s.clone()])
                                            .unwrap_or_default();
                                        let _ = tx
                                            .send(Ok(SubmitResponse {
                                                message: Some(
                                                    submit_response::Message::RequestNodes(
                                                        Box::new(RequestNodes {
                                                            missing_drv_digests: missing_drv,
                                                            missing_source_digests: missing_src,
                                                            wave_id: w.wave_id,
                                                            ..Default::default()
                                                        }),
                                                    ),
                                                ),
                                                ..Default::default()
                                            }))
                                            .await;
                                    }
                                }
                            }
                        }
                    });
                    Response::stream_ok(ReceiverStream::new(rx))
                }
            }
        }

        let pipeline = |mode| Arc::new(PipelineMock { mode }).register(Router::new());

        fn node(digest: [u8; DIGEST_LEN]) -> ([u8; DIGEST_LEN], OfferedNode) {
            let node = OfferedNode {
                drv_digest: digest.to_vec(),
                ..Default::default()
            };
            (digest, node)
        }

        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let ev = Evaluator::new();

        // 1. Two pipelined waves of each kind, answered out of order (wave 2
        // then wave 1), each reply asking for the first digest of its wave.
        rt.block_on(async {
            let (mut session, sh_tx) = mock_session(pipeline(ReplyMode::ReverseTwo), &ev).await;
            let [d1, d2, d3, d4] = [
                [1u8; DIGEST_LEN],
                [2; DIGEST_LEN],
                [3; DIGEST_LEN],
                [4; DIGEST_LEN],
            ];
            // max_nodes = 2 splits (d1, d2) and (d3, d4) into two waves
            let nodes = [d1, d2, d3, d4].into_iter().map(node).collect();
            let missing = session
                .offer_waves_with_limits(nodes, Vec::new(), 2, MAX_OFFER_BYTES)
                .await
                .unwrap();
            assert_eq!(missing.drvs, [d1, d3].into_iter().collect());
            let (s1, s2) = ([8u8; DIGEST_LEN], [9u8; DIGEST_LEN]);
            let missing = session
                .offer_waves_with_limits(Vec::new(), vec![s1, s2], 1, MAX_OFFER_BYTES)
                .await
                .unwrap();
            assert_eq!(missing.sources, [s1, s2].into_iter().collect());
            let _ = sh_tx.send(());
        });

        // 2. Server replying with wave_id = 0 is rejected.
        rt.block_on(async {
            let (mut session, sh_tx) = mock_session(pipeline(ReplyMode::ZeroWaveId), &ev).await;
            let err = session
                .offer_waves(vec![node([7u8; DIGEST_LEN])], Vec::new())
                .await
                .err()
                .expect("wave_id = 0 must be rejected");
            assert!(err.to_string().contains("non-zero"), "{err}");
            let _ = sh_tx.send(());
        });
    }
}
