//! The `grpc://` transport: nix-grpc-store (github.com/Mic92/nix-grpc-store).
//!
//! The evaluator stays synchronous, so one tokio runtime lives inside `Client`
//! and every call is a `block_on`. See `docs/reference/builders.md`.

pub mod backend;
pub mod build;
pub mod config;
pub mod drvwire;
pub mod health;
pub mod sched;

pub use crate::rpc::nix::remote as proto;

use std::error::Error as _;
use std::fmt::Display;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, io, result, thread};

use buffa::view::{MessageView, OwnedView};
use connectrpc::client::{
    CallOptions, ClientConfig, Http2Connection, SharedHttp2Connection, UnaryResponse,
};
use connectrpc::{CompressionRegistry, ConnectError, ErrorCode, Protocol};
use http::Uri;
use http::header::USER_AGENT;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tower::{ServiceExt, service_fn};

use crate::error::{Error, Result};
use crate::fetch::http::tls_builder;

use proto::{NixRemoteClient, SchedulerClient};

pub use config::GrpcConfig;

use crate::build::backend::Backend;
use crate::remote::worker::Options;

/// The build backend of `cfg`'s store, with the build limits of `options`.
pub fn open(cfg: &GrpcConfig, options: &Options) -> Result<Box<dyn Backend>> {
    let limits = build::Limits {
        build_timeout: options.build_timeout,
        max_silent_time: options.max_silent_time,
    };
    Ok(Box::new(backend::Grpc::open(cfg, limits)?))
}

impl GrpcConfig {
    /// store.cc:statusError, with the same hints.
    pub fn status_error(&self, e: &ConnectError, what: &str) -> Error {
        let msg = message(e);
        let mut hint = String::new();
        if !self.insecure && matches!(e.code, ErrorCode::Unauthenticated | ErrorCode::Unavailable) {
            hint = connect_hint(self, &msg);
        }
        Error::Protocol(format!(
            "gRPC {what} on '{}' failed ({:?}): {msg}{hint}",
            self.authority, e.code,
        ))
    }

    fn uri(&self) -> Result<Uri> {
        let scheme = if self.insecure { "http" } else { "https" };
        format!("{scheme}://{}", self.authority)
            .parse()
            .map_err(|e| Error::Usage(format!("grpc://{}: {e}", self.authority)))
    }

    /// store.cc:sslOptions. The balancer's own certificate is public, so the
    /// shared roots verify it; `ca-cert` adds another CA.
    fn tls(&self) -> Result<rustls::ClientConfig> {
        let ca = self.ca_cert.as_deref().map(certs).transpose()?;
        let builder = tls_builder(ca.unwrap_or_default())?;
        let mut tls = match (&self.client_cert, &self.client_key) {
            (Some(cert), Some(key)) => {
                let key_der = PrivateKeyDer::from_pem_slice(&read(key)?)
                    .map_err(|e| Error::Usage(format!("'{}': {e}", key.display())))?;
                builder
                    .with_client_auth_cert(certs(cert)?, key_der)
                    .map_err(|e| Error::Protocol(format!("grpc://{}: TLS: {e}", self.authority)))?
            }
            _ => builder.with_no_client_auth(),
        };
        tls.alpn_protocols = vec![b"h2".to_vec()];
        Ok(tls)
    }

    async fn connect(&self, uri: Uri) -> Result<SharedHttp2Connection> {
        let limit = Duration::from_secs(self.connect_timeout);
        let builder = Http2Connection::builder()
            .establishment_timeout(limit)
            .tcp_connect_timeout(limit)
            .initial_stream_window_size(8 << 20)
            .initial_connection_window_size(32 << 20);
        let conn = if self.insecure {
            builder.connect_plaintext(uri).await
        } else {
            // not `connectrpc/client-tls`, which pulls in `aws-lc-rs`
            let tls = tokio_rustls::TlsConnector::from(Arc::new(self.tls()?));
            let host = uri.host().unwrap_or_default().trim_matches(['[', ']']);
            let name = ServerName::try_from(host.to_string())
                .map_err(|e| Error::Usage(format!("grpc://{}: {e}", self.authority)))?;
            let mut tcp = HttpConnector::new();
            tcp.enforce_http(false);
            tcp.set_nodelay(true);
            tcp.set_connect_timeout(Some(limit));
            let connector = service_fn(move |uri: Uri| {
                let (tcp, tls, name) = (tcp.clone(), tls.clone(), name.clone());
                async move {
                    let tcp = tcp.oneshot(uri).await.map_err(io::Error::other)?;
                    let stream = tls.connect(name, tcp.into_inner()).await?;
                    if stream.get_ref().1.alpn_protocol() != Some(b"h2") {
                        return Err(io::Error::other(
                            "the TLS server did not negotiate HTTP/2 (ALPN h2)",
                        ));
                    }
                    Ok(TokioIo::new(stream))
                }
            });
            builder.connect_with_connector(connector, uri).await
        };
        let conn = conn.map_err(|e| connect_error(self, &message(&e)))?;
        Ok(conn.shared(MAX_QUEUED))
    }
}

/// The message of `e` and of its causes: for a failed connection, only the
/// source chain says why (a TLS alert, a refused connection).
pub fn message(e: &ConnectError) -> String {
    let mut s = e.message.clone().unwrap_or_default();
    let mut src = e.source();
    while let Some(e) = src {
        let next = e.to_string();
        if !s.contains(&next) {
            if !s.is_empty() {
                s.push_str(": ");
            }
            s.push_str(&next);
        }
        src = e.source();
    }
    s
}

fn read(p: &Path) -> Result<Vec<u8>> {
    fs::read(p).map_err(|e| Error::io(format!("cannot read '{}'", p.display()), e))
}

fn certs(p: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let bad = |e: &dyn Display| Error::Usage(format!("'{}': {e}", p.display()));
    let certs: Vec<_> = CertificateDer::pem_slice_iter(&read(p)?)
        .collect::<result::Result<_, _>>()
        .map_err(|e| bad(&e))?;
    if certs.is_empty() {
        return Err(bad(&"no certificate in the file"));
    }
    Ok(certs)
}

/// What `StoreInfo` reported.
#[derive(Debug, Clone, Copy, Default)]
pub struct StoreInfo {
    pub trusted: Option<bool>,
}

/// A connected `grpc://` store: one connection, one runtime, the headers every
/// call carries.
pub struct Client {
    pub cfg: GrpcConfig,
    pub rt: tokio::runtime::Runtime,
    pub stub: NixRemoteClient<SharedHttp2Connection>,
    pub sched: SchedulerClient<SharedHttp2Connection>,
    pub info: StoreInfo,
}

/// The default limits are 4 MiB for a message and 32 MiB for its decoded
/// fields; a NAR frame or the path infos of a closure can be larger.
const MAX_MESSAGE: usize = 256 << 20;

/// Calls that may wait for a reconnect at once. Above any sane `max-builds`.
const MAX_QUEUED: usize = 1024;

impl Client {
    /// Connects and runs `StoreInfo`, which is what `GrpcStore::connect` does.
    pub fn open(cfg: &GrpcConfig) -> Result<Client> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| Error::io("cannot start a tokio runtime", e))?;
        let uri = cfg.uri()?;
        let conn = rt.block_on(cfg.connect(uri.clone()))?;
        let rpc = ClientConfig::new(uri)
            .with_protocol(Protocol::Grpc)
            // the payloads are zstd streams already
            .with_compression(CompressionRegistry::new())
            .with_default_header(USER_AGENT, concat!("iets/", env!("CARGO_PKG_VERSION")));
        let mut c = Client {
            cfg: cfg.clone(),
            rt,
            sched: SchedulerClient::new(conn.clone(), rpc.clone()),
            stub: NixRemoteClient::new(
                conn,
                rpc.with_default_max_message_size(MAX_MESSAGE)
                    .with_default_element_memory_limit(MAX_MESSAGE),
            ),
            info: StoreInfo::default(),
        };
        let reply = c.call("StoreInfo", async |stub, o| {
            stub.store_info_with_options(proto::StoreInfoRequest {}, o)
                .await
        })?;
        c.info = StoreInfo {
            trusted: reply.trusted,
        };
        Ok(c)
    }

    /// One unary call with the store's fixed headers and the `UNAVAILABLE`
    /// retry loop of `GrpcStore::retrying`: the first call waits
    /// `connect-timeout` for the service, later ones get `RESTART_GRACE`.
    pub fn call<V>(
        &self,
        what: &str,
        attempt: impl AsyncFn(
            &NixRemoteClient<SharedHttp2Connection>,
            CallOptions,
        ) -> result::Result<UnaryResponse<OwnedView<V>>, ConnectError>,
    ) -> Result<V::Owned>
    where
        V: MessageView<'static>,
    {
        let deadline = Instant::now() + Duration::from_secs(self.cfg.connect_timeout);
        let mut pause = Duration::from_millis(500);
        loop {
            let options = call_options(&self.headers()?);
            match self.rt.block_on(attempt(&self.stub, options)) {
                Ok(resp) => return Ok(resp.into_owned()),
                Err(e) => {
                    if !gone_away(&e) || Instant::now() + pause > deadline {
                        return Err(self.status_error(&e, what));
                    }
                    errln!(
                        "{}: {}, retrying",
                        self.cfg.authority,
                        first_line(&message(&e))
                    );
                    thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(4));
                }
            }
        }
    }

    pub fn status_error(&self, e: &ConnectError, what: &str) -> Error {
        self.cfg.status_error(e, what)
    }

    /// The headers `StaticHeaders` stamps on every call plus the per-call
    /// bearer token, which the C++ `TokenFileCredentials` re-reads each time.
    pub fn headers(&self) -> Result<Headers> {
        let mut h = Vec::new();
        if !self.cfg.system.is_empty() {
            h.push(("x-nix-system", self.cfg.system.clone()));
        }
        if let Some(path) = &self.cfg.token_file {
            let token = String::from_utf8_lossy(&read(path)?).trim().to_string();
            if token.is_empty() || token.contains(['\r', '\n']) {
                return Err(Error::Usage(format!(
                    "token file '{}' is empty or multi-line",
                    path.display()
                )));
            }
            h.push(("authorization", format!("Bearer {token}")));
        }
        Ok(h)
    }
}

/// Metadata this client sets: `x-nix-system` and `authorization` on every
/// call, plus `x-nix-features` and `x-nix-worker` on a build.
pub type Headers = Vec<(&'static str, String)>;

/// The options of a call with `headers` in its initial metadata.
pub fn call_options(headers: &Headers) -> CallOptions {
    headers.iter().fold(CallOptions::default(), |o, (k, v)| {
        o.with_header(*k, v.as_str())
    })
}

/// store.cc:transportError: gRPC folds every connect failure into
/// `UNAVAILABLE`, only the text tells TCP from TLS apart.
fn transport_error(msg: &str) -> bool {
    [
        "Connection refused",
        "Connection reset",
        "No route",
        "unreachable",
        "timed out",
        "did not complete within", // connectrpc's `establishment_timeout`
        "DNS",
        "GOAWAY",
        "error trying to connect",
        "tcp connect error",
    ]
    .iter()
    .any(|n| msg.contains(n))
}

/// store.cc:goneAway: a worker or the balancer restarting under us.
pub fn gone_away(e: &ConnectError) -> bool {
    let msg = message(e);
    match e.code {
        ErrorCode::Unavailable => {
            transport_error(&msg) || msg.contains("upstream") || msg.contains("shutting down")
        }
        ErrorCode::Canceled => msg.contains("Cancelling all calls"),
        _ => false,
    }
}

pub fn first_line(msg: &str) -> &str {
    msg.split('\n').next().unwrap_or(msg)
}

fn connect_hint(cfg: &GrpcConfig, msg: &str) -> String {
    if transport_error(msg) {
        return "\nhint: could not reach the server (TCP/DNS), not a certificate problem."
            .to_string();
    }
    if [
        "handshake",
        "Handshake",
        "SSL",
        "TLS",
        "certificate",
        "Socket closed",
    ]
    .iter()
    .any(|n| msg.contains(n))
    {
        if cfg.client_cert.is_none() && cfg.token_file.is_none() {
            return "\nhint: TLS handshake failed and no client certificate was presented. \
                    Set 'client-cert'/'client-key' or 'token-file'."
                .to_string();
        }
        return "\nhint: TLS handshake failed: the server certificate is not trusted by our CA \
                bundle, the server rejected our client certificate, or the peer is not \
                speaking TLS."
            .to_string();
    }
    String::new()
}

fn connect_error(cfg: &GrpcConfig, msg: &str) -> Error {
    Error::Protocol(format!(
        "cannot connect to '{}': {msg}{}",
        cfg.url(),
        connect_hint(cfg, msg)
    ))
}
