//! Shared ConnectRPC endpoint parsing and HTTP/2 transport.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{CompressionRegistry, ConnectError, Protocol, ZstdProvider};
use http::Uri;
use http::header::{AUTHORIZATION, HeaderValue};
use hyper_util::rt::TokioIo;
use percent_encoding::percent_decode_str;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio_rustls::TlsConnector;
use tower::service_fn;

use crate::error::{Error, Result};
use crate::fetch::http::{Url, netrc_authorization, tls_config};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const H2_STREAM_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
pub const H2_CONN_WINDOW_BYTES: u32 = 32 * 1024 * 1024;
pub const H2_MAX_FRAME_BYTES: u32 = 1024 * 1024;
const H2_MAX_SEND_BUF_BYTES: usize = 2 * 1024 * 1024;
pub const ZSTD_LEVEL: i32 = 1;

#[derive(Clone, PartialEq, Eq)]
enum Target {
    Tcp {
        host: String,
        port: u16,
        tls: bool,
    },
    #[cfg(unix)]
    Unix(PathBuf),
}

/// Validated ConnectRPC endpoint with credentials stripped from `base_uri` and
/// redacted from `Display` and `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    target: Target,
    base_uri: Uri,
    display: String,
    authorization: Option<HeaderValue>,
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display)
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("endpoint", &self.display)
            .field("authenticated", &self.authorization.is_some())
            .finish()
    }
}

impl Endpoint {
    /// Parses an `http://`, `https://`, or `unix://` URL, forwarding any query
    /// parameter other than `token-file` to `on_param`.
    ///
    /// Supports `?token-file=<path>` on `https://` and `unix://`, plus URL
    /// `user:password` and `netrc-file` on `https://`. Rejects credentials on
    /// cleartext `http://`.
    pub(crate) fn parse_with_query(
        raw: &str,
        label: &str,
        on_param: &mut dyn FnMut(&str, &str) -> Result<()>,
    ) -> Result<Self> {
        if let Some(rest) = raw.strip_prefix("unix://") {
            return Self::parse_unix(rest, label, on_param);
        }
        let mut parsed =
            url::Url::parse(raw).map_err(|e| Error::Usage(format!("invalid {label} URL: {e}")))?;
        if parsed.fragment().is_some() {
            return Err(Error::Usage(format!(
                "{label} URL must not contain a fragment"
            )));
        }
        let is_https = match parsed.scheme() {
            "http" => false,
            "https" => true,
            other => {
                return Err(Error::Usage(format!(
                    "{label} URL scheme '{other}' is not supported; use http://, https://, or unix://"
                )));
            }
        };
        let host = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| Error::Usage(format!("{label} URL is missing a host")))?
            .trim_matches(['[', ']'])
            .to_string();
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| Error::Usage(format!("{label} URL is missing a port")))?;
        let token_file = parse_query(parsed.query(), label, on_param)?;
        let has_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
        if !is_https && (token_file.is_some() || has_userinfo) {
            return Err(Error::Usage(format!(
                "{label} refuses credentials over cleartext http://; use https:// or unix://"
            )));
        }
        if token_file.is_some() && has_userinfo {
            return Err(Error::Usage(format!(
                "{label} URL cannot combine userinfo with token-file"
            )));
        }
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        let display = parsed.as_str().trim_end_matches('/').to_string();
        let base_uri: Uri = display
            .parse()
            .map_err(|e| Error::Usage(format!("invalid {label} URI '{display}': {e}")))?;

        let auth_str = if let Some(path) = token_file {
            Some(read_bearer_token(&path)?)
        } else if is_https {
            let u =
                Url::parse(raw).map_err(|e| Error::Usage(format!("invalid {label} URL: {e}")))?;
            u.basic()
                .or_else(|| netrc_authorization(raw, &[]))
                .map(|(_, v)| v)
        } else {
            None
        };
        let authorization = auth_str.map(|v| sensitive_header(&v, label)).transpose()?;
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

    /// Parses an `http://`, `https://`, or `unix://` URL accepting only
    /// `token-file` in the query string.
    pub(crate) fn parse(raw: &str, label: &str) -> Result<Self> {
        Self::parse_with_query(raw, label, &mut |k, _| {
            Err(Error::Usage(format!(
                "unknown {label} query parameter '{k}'"
            )))
        })
    }

    #[cfg(unix)]
    fn parse_unix(
        rest: &str,
        label: &str,
        on_param: &mut dyn FnMut(&str, &str) -> Result<()>,
    ) -> Result<Self> {
        if rest.contains('#') {
            return Err(Error::Usage(format!(
                "{label} URL must not contain a fragment"
            )));
        }
        let (path_part, query) = match rest.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (rest, None),
        };
        let decoded = percent_decode_str(path_part).decode_utf8().map_err(|e| {
            Error::Usage(format!(
                "invalid percent-encoding in {label} unix:// path: {e}"
            ))
        })?;
        if decoded.is_empty() {
            return Err(Error::Usage(format!(
                "{label} unix:// URL is missing a socket path"
            )));
        }
        let path = PathBuf::from(decoded.as_ref());
        let token_file = parse_query(query, label, on_param)?;
        let authorization = token_file
            .map(|p| read_bearer_token(&p).and_then(|v| sensitive_header(&v, label)))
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
    fn parse_unix(
        _rest: &str,
        label: &str,
        _on_param: &mut dyn FnMut(&str, &str) -> Result<()>,
    ) -> Result<Self> {
        Err(Error::Unsupported(format!(
            "{label} unix:// is only supported on Unix platforms"
        )))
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

    pub(crate) fn display(&self) -> &str {
        &self.display
    }

    pub(crate) fn is_authenticated(&self) -> bool {
        self.authorization.is_some()
    }

    #[cfg(test)]
    pub(crate) fn authorization(&self) -> Option<&HeaderValue> {
        self.authorization.as_ref()
    }

    /// Builds a binary ConnectRPC [`ClientConfig`] with zstd request
    /// compression enabled over TCP and skipped on same-host Unix sockets.
    pub(crate) fn client_config(&self, max_frame_bytes: usize) -> ClientConfig {
        let mut cfg = ClientConfig::new(self.base_uri.clone())
            .with_protocol(Protocol::Connect)
            .proto()
            .with_default_max_message_size(max_frame_bytes)
            .with_default_element_memory_limit(max_frame_bytes);
        if !self.is_unix() {
            cfg = cfg
                .with_compression(
                    CompressionRegistry::new().register(ZstdProvider::with_level(ZSTD_LEVEL)),
                )
                .compress_requests("zstd");
        }
        if let Some(auth) = &self.authorization {
            cfg = cfg.with_default_header(AUTHORIZATION, auth.clone());
        }
        cfg
    }
}

fn parse_query(
    query: Option<&str>,
    label: &str,
    on_param: &mut dyn FnMut(&str, &str) -> Result<()>,
) -> Result<Option<PathBuf>> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Ok(None);
    };
    let mut token_file = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k != "token-file" {
            on_param(k, v)?;
            continue;
        }
        if token_file.is_some() {
            return Err(Error::Usage(format!(
                "duplicate {label} query parameter 'token-file'"
            )));
        }
        let decoded = percent_decode_str(v)
            .decode_utf8()
            .map_err(|e| Error::Usage(format!("invalid percent-encoding in token-file: {e}")))?;
        if decoded.is_empty() {
            return Err(Error::Usage(format!(
                "{label} token-file must not be empty"
            )));
        }
        token_file = Some(PathBuf::from(decoded.as_ref()));
    }
    Ok(token_file)
}

/// Reads a single-line bearer token from `path` and formats `Bearer <token>`.
pub fn read_bearer_token(path: &Path) -> Result<String> {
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

fn sensitive_header(value: &str, label: &str) -> Result<HeaderValue> {
    let mut hv = HeaderValue::from_str(value).map_err(|_| {
        Error::Usage(format!(
            "{label} authorization value contains invalid header bytes"
        ))
    })?;
    hv.set_sensitive(true);
    Ok(hv)
}

fn tls_h2() -> Result<Arc<rustls::ClientConfig>> {
    static TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    tls_config(&TLS, b"h2")
}

/// Starts a single-worker Tokio runtime that drives HTTP/2 flow control and
/// keepalive PINGs.
pub(crate) fn io_runtime(thread_name: &str, what: &str) -> Result<Runtime> {
    RuntimeBuilder::new_multi_thread()
        .worker_threads(1)
        .thread_name(thread_name)
        .enable_all()
        .build()
        .map_err(|e| Error::io(what, e))
}

/// Opens a shared HTTP/2 connection to `endpoint` allowing up to
/// `max_concurrent` in-flight requests.
pub(crate) async fn connect_h2(
    endpoint: &Endpoint,
    max_concurrent: usize,
    map_err: impl FnOnce(&ConnectError) -> Error,
) -> Result<SharedHttp2Connection> {
    // Explicit windows avoid hyper's `adaptive_window(true)` resetting both
    // initial windows to 64 KiB, which stalls bursty transfers on LAN and Unix
    // sockets.
    let builder = Http2Connection::builder()
        .establishment_timeout(CONNECT_TIMEOUT)
        .adaptive_window(false)
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(10))
        .keep_alive_while_idle(true)
        .h2_settings(|b| {
            b.initial_stream_window_size(H2_STREAM_WINDOW_BYTES)
                .initial_connection_window_size(H2_CONN_WINDOW_BYTES)
                .max_frame_size(H2_MAX_FRAME_BYTES)
                .max_send_buf_size(H2_MAX_SEND_BUF_BYTES);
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
            // Dial TLS with iets's existing rustls config instead of enabling
            // `connectrpc/client-tls`, which pulls in `aws-lc-rs`.
            let server_name = ServerName::try_from(host.clone())
                .map_err(|e| Error::Usage(format!("invalid TLS host '{host}': {e}")))?;
            let tls = TlsConnector::from(tls_h2()?);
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
    .map_err(|e| map_err(&e))?;
    Ok(conn.shared(max_concurrent))
}
