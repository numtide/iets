//! The network half of [`super`]: hyper over tokio-rustls, the stack tonic
//! already brings; no libcurl. Redirects are followed like filetransfer.cc
//! (`CURLOPT_FOLLOWLOCATION`, `CURLOPT_MAXREDIRS` 10). Credentials follow a
//! redirect only as libcurl lets them: see `redirect`.
//!
//! The body is never held whole: hyper runs on a thread of its own and hands
//! its frames to a bounded queue, the caller's thread reads that queue through
//! the decompressor, and both ends stop when the other does.

use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};
use std::future::Future;
use std::io::{self, ErrorKind, Read};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{result, thread};

use http_body_util::BodyExt;
use tokio::sync::oneshot;

use super::{Limits, MAX_FILTERS, bad, get_or_read, local_path, read, shown};
use crate::error::{Error, Result};
use crate::fetch::http::netrc;
use crate::fetch::{credential, roots};
use crate::log;
use crate::remote::worker;
use crate::session::Session;
use crate::store::hash;
use crate::sys;

/// filetransfer.cc:CURLOPT_MAXREDIRS.
const MAX_REDIRECTS: usize = 10;

/// filetransfer.hh:`filetransfer-retry-attempts`. The setting itself is the
/// daemon's (`docs/reference/settings.md`), so this is its default, fixed.
const TRIES: u32 = 5;

/// filetransfer.hh:`filetransfer-retry-max-delay`, in ms.
const MAX_DELAY: u64 = 60_000;

/// Body frames in flight between hyper and the reader. hyper's frames are tens
/// of kilobytes, so this is the download's whole memory cost.
const QUEUE: usize = 16;

/// `fut`, or `why` once `limit` has passed.
async fn within<T>(
    limit: Option<Duration>,
    why: impl FnOnce() -> Error,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    match limit {
        None => fut.await,
        Some(d) => tokio::time::timeout(d, fut).await.map_err(|_| why())?,
    }
}

/// The socket under TLS and hyper, with `stalled-download-timeout`: a read
/// that has waited `limit` fails with [`Stalled`] only if the kernel holds no
/// byte for it either. Like curl, which tries the socket before
/// `Curl_speedcheck`, a read is tried before the clock, so the time the
/// process was stopped or not scheduled is no stall.
struct Watched {
    tcp: tokio::net::TcpStream,
    limit: Option<Duration>,
    wait: Option<Pin<Box<tokio::time::Sleep>>>,
}

/// The error under hyper's when [`Watched`] gives up.
#[derive(Debug)]
struct Stalled;

impl Display for Stalled {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("no byte arrived within stalled-download-timeout")
    }
}

impl StdError for Stalled {}

/// Whether `e` or one of its causes is [`Stalled`].
fn is_stall(e: &(dyn StdError + 'static)) -> bool {
    let mut at = Some(e);
    while let Some(e) = at {
        let ours = e.downcast_ref::<io::Error>().and_then(|e| e.get_ref());
        if ours.is_some_and(|e| e.is::<Stalled>()) {
            return true;
        }
        at = e.source();
    }
    false
}

/// tokio drops the readiness of an `epoll_wait` that SIGCONT interrupts and
/// still fires the timers that the stop overran, so the kernel decides. No
/// `MSG_DONTWAIT`, which Windows lacks: tokio sockets are nonblocking.
fn arrived(tcp: &tokio::net::TcpStream) -> bool {
    let peek = rustix::net::RecvFlags::PEEK;
    rustix::net::recv(tcp, &mut [0u8; 1][..], peek) != Err(rustix::io::Errno::WOULDBLOCK)
}

impl tokio::io::AsyncRead for Watched {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let read = Pin::new(&mut this.tcp).poll_read(cx, buf);
        let Some(limit) = this.limit.filter(|_| read.is_pending()) else {
            this.wait = None;
            return read;
        };
        let wait = (this.wait).get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        loop {
            if tokio::time::Instant::now() >= wait.deadline() {
                if !arrived(&this.tcp) {
                    return Poll::Ready(Err(io::Error::new(ErrorKind::TimedOut, Stalled)));
                }
                wait.as_mut().reset(tokio::time::Instant::now() + limit);
            }
            if wait.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
    }
}

impl tokio::io::AsyncWrite for Watched {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().tcp).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().tcp).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().tcp).poll_shutdown(cx)
    }
}

/// What a URL was split into; `target` is the request line's path and query.
struct Url {
    https: bool,
    host: String,
    port: u16,
    target: String,
    /// `user:password` before the host, percent-decoded.
    userinfo: Option<String>,
}

impl Url {
    fn parse(url: &str) -> Result<Url> {
        let (scheme, rest) = url.split_once("://").ok_or_else(|| bad(url, "no scheme"))?;
        let https = match scheme {
            "https" => true,
            "http" => false,
            other => return Err(bad(url, &format!("unsupported scheme '{other}'"))),
        };
        let (authority, path) = match rest.find(['/', '?', '#']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let (userinfo, authority) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(worker::percent_decode(u)), h),
            None => (None, authority),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h, p.parse::<u16>().map_err(|_| bad(url, "bad port"))?)
            }
            _ => (authority, if https { 443 } else { 80 }),
        };
        if host.is_empty() {
            return Err(bad(url, "no host"));
        }
        Ok(Url {
            https,
            host: host.to_string(),
            port,
            target: if path.is_empty() {
                "/".to_string()
            } else {
                path.to_string()
            },
            userinfo,
        })
    }

    /// libcurl sends the URL's `user:password` as Basic credentials on the
    /// first request, without waiting for a challenge (`CURLAUTH_BASIC` is its
    /// default `CURLOPT_HTTPAUTH`).
    fn basic(&self) -> Option<(String, String)> {
        let u = self.userinfo.as_ref()?;
        let b64 = hash::base64_encode(u.as_bytes());
        Some(("Authorization".into(), format!("Basic {b64}")))
    }

    fn authority(&self) -> String {
        let default = if self.https { 443 } else { 80 };
        if self.port == default {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// A redirect from `from` to `to` in a transfer that began at `first`: whether
/// the credentials go along. libcurl sends a custom `Authorization` only to the
/// first scheme, host and port (http.c:Curl_allow_auth_to_host, the
/// CVE-2022-27776 fix), and filetransfer.cc never sets
/// `CURLOPT_UNRESTRICTED_AUTH`. iets's headers are all credentials, so the rule
/// covers `Private-token` too. An https-to-http redirect is refused: libcurl
/// allows it, but it drops TLS from a download nothing has verified yet.
fn redirect(first: &Url, from: &Url, to: &Url) -> result::Result<bool, &'static str> {
    if from.https && !to.https {
        return Err("refusing a redirect from https to http");
    }
    Ok(first.https == to.https
        && first.host.eq_ignore_ascii_case(&to.host)
        && first.port == to.port)
}

/// Whether `location` starts with a scheme, and so is absolute. What comes
/// before `://` must be a scheme (RFC 3986): a `://` in a query is not one.
fn has_scheme(location: &str) -> bool {
    let Some((s, _)) = location.split_once("://") else {
        return false;
    };
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
}

/// `.` and `..` segments removed, as a URL path has them removed
/// (RFC 3986:5.2.4). A `..` at the top removes nothing.
fn normalise(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let slash = path.ends_with(['/', '.']) && !out.is_empty();
    format!("/{}{}", out.join("/"), if slash { "/" } else { "" })
}

/// `Location` against the URL it came from: absolute, host-relative or
/// path-relative (libcurl resolves all three).
fn resolve(base: &str, location: &str) -> String {
    if has_scheme(location) {
        return location.to_string();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("https", base));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let joined = if location.starts_with('/') {
        location.to_string()
    } else {
        let path = &rest[authority.len()..];
        let path = path.split(['?', '#']).next().unwrap_or(path);
        format!(
            "{}/{location}",
            path.rsplit_once('/').map_or("", |(d, _)| d)
        )
    };
    let (path, tail) = joined.split_at(joined.find(['?', '#']).unwrap_or(joined.len()));
    format!("{scheme}://{authority}{}{tail}", normalise(path))
}

/// Process-wide on purpose: it is immutable, costly to build, and holds no
/// run state, so two sessions may share it.
fn tls() -> Result<Arc<rustls::ClientConfig>> {
    static TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if let Some(cfg) = TLS.get() {
        return Ok(cfg.clone());
    }
    let roots = rustls::RootCertStore::from_iter(roots::roots()?.iter().cloned());
    let mut cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TLS.get_or_init(|| Arc::new(cfg)).clone())
}

const ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";

fn content_codings(url: &str, headers: &hyper::HeaderMap) -> Result<Vec<String>> {
    let mut codings = Vec::new();
    for value in headers.get_all("content-encoding") {
        let value = value
            .to_str()
            .map_err(|_| bad(url, "invalid Content-Encoding"))?;
        for coding in value.split(',').map(str::trim) {
            if !coding.is_empty() && !coding.eq_ignore_ascii_case("identity") {
                if codings.len() == MAX_FILTERS {
                    return Err(bad(url, "too many HTTP content codings"));
                }
                codings.push(coding.to_ascii_lowercase());
            }
        }
    }
    Ok(codings)
}

/// GETs to one origin over one connection that stays open between them, for
/// many small bodies such as a binary cache's narinfos, where a new
/// connection per request costs more than the request. Anything but a 200 on
/// the kept connection is left to [`get_or_read`], which follows redirects,
/// retries and reads the `file:` URL of a local cache.
pub struct Kept {
    rt: tokio::runtime::Runtime,
    conn: Option<(String, Sender, Driver)>,
}

impl Kept {
    pub fn new() -> Result<Kept> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::io("cannot start a tokio runtime", e))?;
        Ok(Kept { rt, conn: None })
    }

    /// The body of `url`.
    pub fn get(&mut self, url: &str, limits: Limits) -> Result<Vec<u8>> {
        if local_path(url).is_none() && !Session::current().settings().offline {
            let rt = &self.rt;
            match rt.block_on(Self::kept(&mut self.conn, url, limits)) {
                Ok(Some((body, codings))) => {
                    if codings.is_empty() {
                        return Ok(body);
                    }
                    let mut decoded = Vec::new();
                    let raw = Box::new(io::Cursor::new(body));
                    read(url, raw, limits, false, &codings, &mut decoded)?;
                    return Ok(decoded);
                }
                Ok(None) | Err(_) => self.conn = None,
            }
        }
        let mut body = Vec::new();
        get_or_read(url, &[], limits, false, &mut body)?;
        Ok(body)
    }

    /// `None` for a status other than 200.
    async fn kept(
        conn: &mut Option<(String, Sender, Driver)>,
        url: &str,
        limits: Limits,
    ) -> Result<Option<(Vec<u8>, Vec<String>)>> {
        let u = Url::parse(url)?;
        let origin = format!(
            "{}://{}",
            if u.https { "https" } else { "http" },
            u.authority()
        );
        if conn
            .as_ref()
            .is_none_or(|(o, s, _)| *o != origin || s.is_closed())
        {
            if let Some((_, _, d)) = conn.take() {
                d.abort();
            }
            let (s, d) = connect(&u, url, limits).await?;
            *conn = Some((origin, s, d));
        }
        let (_, sender, _) = conn.as_mut().expect("connected above");
        sender
            .ready()
            .await
            .map_err(|e| bad(url, &format!("request failed: {e}")))?;
        let mut req = hyper::Request::builder()
            .uri(&u.target)
            .header("host", u.authority())
            .header("accept-encoding", ACCEPT_ENCODING)
            .header("user-agent", concat!("iets/", env!("CARGO_PKG_VERSION")));
        if let Some((name, value)) = u
            .basic()
            .or_else(|| credential::authorization(url, &[]))
            .or_else(|| netrc::authorization(url, &[]))
        {
            req = req.header(name.as_str(), value.as_str());
        }
        let req = req
            .body(http_body_util::Full::new(hyper::body::Bytes::new()))
            .map_err(|e| bad(url, &format!("bad request: {e}")))?;
        let mut res = sender
            .send_request(req)
            .await
            .map_err(|e| bad(url, &format!("request failed: {e}")))?;
        if res.status().as_u16() != 200 {
            return Ok(None);
        }
        let codings = content_codings(url, res.headers())?;
        let mut body = Vec::new();
        while let Some(frame) = res.frame().await {
            let frame =
                frame.map_err(|e| bad(url, &format!("reading the response failed: {e}")))?;
            if let Ok(data) = frame.into_data() {
                body.extend_from_slice(&data);
                if body.len() as u64 > limits.max_size {
                    let why = format!("over the fetch-max-size of {} bytes", limits.max_size);
                    return Err(bad(url, &why));
                }
            }
        }
        Ok(Some((body, codings)))
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some((_, _, d)) = self.conn.take() {
            d.abort();
        }
    }
}

/// The body of `url` as `read` takes it, on the caller's thread, while hyper
/// downloads it on another.
pub(super) fn fetch(
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    limits: Limits,
    read: impl FnOnce(Box<dyn Read>, &[String]) -> Result<u64>,
) -> Result<(u64, Option<String>)> {
    let (tx, rx) = tokio::sync::mpsc::channel(QUEUE);
    let (head, codings) = oneshot::channel();
    let (cancel, cancelled) = oneshot::channel::<()>();
    let target = url.to_string();
    let sent = headers.to_vec();
    let download = thread::spawn(move || -> Result<Option<String>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::io("cannot start a tokio runtime", e))?;
        rt.block_on(async {
            tokio::select! {
                result = stream(&target, &sent, body, limits, head, tx) => result,
                _ = cancelled => Ok(None),
            }
        })
    });
    let queued = Queued {
        rx,
        at: Vec::new(),
        pos: 0,
    };
    let got = codings
        .blocking_recv()
        .map(|codings| read(Box::new(queued), &codings));
    // A decoder may finish before the HTTP body. Only failure cancels the download.
    if matches!(got, Ok(Err(_))) {
        drop(cancel);
    }
    let sent = download
        .join()
        .map_err(|_| Error::Store("the download thread panicked".into()))?;
    if let Ok(Err(e)) = got {
        return Err(e);
    }
    let immutable = sent?;
    let n = got.map_err(|_| bad(url, "missing HTTP response headers"))??;
    Ok((n, immutable))
}

/// The reading half of the queue: hyper's frames, one after the other.
struct Queued {
    rx: tokio::sync::mpsc::Receiver<result::Result<Vec<u8>, String>>,
    at: Vec<u8>,
    pos: usize,
}

impl Read for Queued {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.at.len() {
            match self.rx.blocking_recv() {
                None => return Ok(0),
                Some(Err(e)) => return Err(io::Error::other(e)),
                Some(Ok(chunk)) => {
                    self.at = chunk;
                    self.pos = 0;
                }
            }
        }
        let n = buf.len().min(self.at.len() - self.pos);
        buf[..n].copy_from_slice(&self.at[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// filetransfer.cc: the URL of a `Link: <URL>; rel="immutable"` header, by
/// which a server names the locked form of the URL it answered for.
fn immutable_link(headers: &hyper::HeaderMap) -> Option<String> {
    ["link", "x-amz-meta-link"]
        .iter()
        .flat_map(|name| headers.get_all(*name))
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.trim().strip_prefix('<')?.split_once('>'))
        .filter(|(_, rel)| rel.eq_ignore_ascii_case("; rel=\"immutable\""))
        .map(|(url, _)| url.to_string())
        .next_back()
}

/// Follows redirects and pushes the frames of the 200 into `tx`. Returns the
/// [`immutable_link`] of the last response that had one, a redirect included.
async fn stream(
    url: &str,
    headers: &[(String, String)],
    mut body: Option<Vec<u8>>,
    limits: Limits,
    head: oneshot::Sender<Vec<String>>,
    tx: tokio::sync::mpsc::Sender<result::Result<Vec<u8>, String>>,
) -> Result<Option<String>> {
    let first = Url::parse(url)?;
    let mut sent = headers.to_vec();
    sent.extend(first.basic());
    let headers = &sent[..];
    let mut current = url.to_string();
    let mut credentials = true;
    let (mut redirects, mut attempt) = (0usize, 0u32);
    let mut immutable = None;
    loop {
        let creds = if credentials { headers } else { &[] };
        let (mut res, driver) = once(&current, creds, body.as_deref(), limits).await?;
        let status = res.status().as_u16();
        if matches!(status, 200 | 301 | 302 | 303 | 307 | 308) {
            immutable = immutable_link(res.headers()).or(immutable);
        }
        match status {
            200 => {
                let _ = head.send(content_codings(&current, res.headers())?);
                let mut remaining = limits.encoded_budget();
                let sent = loop {
                    let next = res.frame().await.transpose().map_err(|e| {
                        if is_stall(&e) {
                            bad(&current, "the download stalled (stalled-download-timeout)")
                        } else {
                            bad(&current, &format!("reading the response failed: {e}"))
                        }
                    });
                    let frame = match next {
                        Ok(Some(f)) => f,
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(e),
                    };
                    if let Ok(data) = frame.into_data() {
                        let Some(left) = remaining.checked_sub(data.len() as u64) else {
                            break Err(bad(
                                &current,
                                "encoded HTTP body exceeds the download limit",
                            ));
                        };
                        remaining = left;
                        // A successful decoder may finish before the HTTP body.
                        if let Ok(slot) = tx.reserve().await {
                            slot.send(Ok(data.to_vec()));
                        }
                    }
                };
                if let Err(e) = &sent {
                    let _ = tx.send(Err(e.to_string())).await;
                }
                driver.abort();
                return sent.map(|()| immutable);
            }
            301 | 302 | 303 | 307 | 308 => {
                driver.abort();
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(bad(url, &format!("more than {MAX_REDIRECTS} redirects")));
                }
                let Some(to) = res.headers().get("location").and_then(|v| v.to_str().ok()) else {
                    return Err(bad(&current, &format!("HTTP {status} with no Location")));
                };
                let next = resolve(&current, to);
                // RFC 9110: only 307 and 308 repeat the method
                if !matches!(status, 307 | 308) {
                    body = None;
                }
                credentials = redirect(&first, &Url::parse(&current)?, &Url::parse(&next)?)
                    .map_err(|why| bad(&next, why))?;
                current = next;
            }
            other => {
                driver.abort();
                attempt += 1;
                let Some(base) = transient(other).filter(|_| attempt < TRIES) else {
                    return Err(bad(&current, &format!("HTTP status {other}")));
                };
                let asked = retry_after(res.headers(), SystemTime::now());
                let ms = retry_delay((base << (attempt - 1)).min(MAX_DELAY), asked);
                log::evaluation_message(&format!(
                    "warning: unable to download '{}': HTTP error {other}; \
                     retrying in {ms} ms (attempt {attempt}/{TRIES})",
                    shown(&current)
                ));
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        }
    }
}

/// filetransfer.cc:finish and maybeRetry: the statuses Nix treats as
/// transient, and the delay each one starts from, in ms
/// (`filetransfer-retry-delay`, and `filetransfer-retry-delay-rate-limited`
/// for 429 and 503). 404, 410 and the authorisation failures are final, as
/// are 501, 505 and 511.
fn transient(status: u16) -> Option<u64> {
    match status {
        429 | 503 => Some(5000),
        408 => Some(100),
        501 | 505 | 511 => None,
        _ if (500..600).contains(&status) => Some(100),
        _ => None,
    }
}

type Started = (hyper::Response<hyper::body::Incoming>, Driver);

/// One request: the status, the `Location` header, the body not yet read, and
/// the connection task that must live as long as the body. The wait for the
/// status line counts as a stall.
/// filetransfer.cc:computeRetryDelayMs with `filetransfer-retry-jitter` on:
/// a random wait from `asked` to `asked + backoff`, in ms. `asked` is what
/// the server gave in `Retry-After`, and no limit applies to it.
fn retry_delay(backoff: u64, asked: Option<u64>) -> u64 {
    let mut seed = [0u8; 8];
    sys::random(&mut seed);
    let part = u64::from_le_bytes(seed) % (backoff + 1);
    asked.unwrap_or(0).saturating_add(part)
}

/// The wait that `Retry-After` asks for, in ms: a count of seconds, or a
/// date in the one form RFC 9110 lets a server send. A date in the past
/// is 0.
fn retry_after(headers: &hyper::HeaderMap, now: SystemTime) -> Option<u64> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    let seconds = match value.parse::<u32>() {
        Ok(n) => u64::from(n),
        Err(_) => {
            let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
            imf_fixdate(value)?.saturating_sub(now)
        }
    };
    Some(seconds.saturating_mul(1000))
}

/// `Sun, 06 Nov 1994 08:49:37 GMT` as seconds since the epoch.
fn imf_fixdate(s: &str) -> Option<u64> {
    let mut words = s.split(' ');
    let (_weekday, day, month, year, time, zone) = (
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
    );
    if zone != "GMT" || words.next().is_some() {
        return None;
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.iter().position(|m| *m == month)? as u64;
    let (day, year) = (day.parse::<u64>().ok()?, year.parse::<u64>().ok()?);
    let mut clock = time.split(':').map(|n| n.parse::<u64>().ok());
    let (h, m, sec) = (clock.next()??, clock.next()??, clock.next()??);
    let in_range =
        (1..=31).contains(&day) && (1970..=9999).contains(&year) && h < 24 && m < 60 && sec < 61;
    if !in_range || clock.next().is_some() {
        return None;
    }
    // days from civil, with the year starting in March
    let y = if month < 2 { year - 1 } else { year };
    let shifted = (month + 10) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = (y % 400) * 365 + (y % 400) / 4 - (y % 400) / 100 + day_of_year;
    let days = (y / 400) * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + h * 3600 + m * 60 + sec)
}

async fn once(
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    limits: Limits,
) -> Result<Started> {
    let u = Url::parse(url)?;
    let (mut sender, driver) = connect(&u, url, limits).await?;

    let mut req = hyper::Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(&u.target)
        .header("host", u.authority())
        .header("accept-encoding", ACCEPT_ENCODING)
        .header("user-agent", concat!("iets/", env!("CARGO_PKG_VERSION")));
    for (name, value) in headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let req = req
        .body(http_body_util::Full::new(hyper::body::Bytes::from(
            body.unwrap_or_default().to_vec(),
        )))
        .map_err(|e| bad(url, &format!("bad request: {e}")))?;
    let res = sender.send_request(req).await.map_err(|e| {
        if is_stall(&e) {
            bad(url, "no response (stalled-download-timeout)")
        } else {
            bad(url, &format!("request failed: {e}"))
        }
    })?;
    Ok((res, driver))
}

type Sender = hyper::client::conn::http1::SendRequest<http_body_util::Full<hyper::body::Bytes>>;
type Driver = tokio::task::JoinHandle<result::Result<(), hyper::Error>>;

/// A connection to `u`'s origin and the task that drives it. `connect-timeout`
/// covers TCP and TLS, as `CURLOPT_CONNECTTIMEOUT` does.
async fn connect(u: &Url, url: &str, limits: Limits) -> Result<(Sender, Driver)> {
    let timed_out = || bad(url, "the connection timed out (connect-timeout)");
    let io = within(limits.connect, timed_out, async {
        let stream = tokio::net::TcpStream::connect((u.host.as_str(), u.port))
            .await
            .map_err(|e| Error::io(format!("cannot connect to '{}'", u.authority()), e))?;
        let stream = Watched {
            tcp: stream,
            limit: limits.stall,
            wait: None,
        };
        if !u.https {
            return Ok(Box::new(stream) as Box<dyn Stream>);
        }
        let name = rustls::pki_types::ServerName::try_from(u.host.clone())
            .map_err(|_| bad(url, "the host is not a valid TLS name"))?;
        let tls = tokio_rustls::TlsConnector::from(tls()?);
        let tls = tls
            .connect(name, stream)
            .await
            .map_err(|e| Error::io(format!("TLS handshake with '{}'", u.host), e))?;
        Ok(Box::new(tls) as Box<dyn Stream>)
    })
    .await?;
    let (sender, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(io))
        .await
        .map_err(|e| bad(url, &format!("HTTP handshake failed: {e}")))?;
    Ok((sender, tokio::spawn(conn)))
}

trait Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Stream for T {}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(value: &str, now: u64) -> Option<u64> {
        let mut headers = hyper::HeaderMap::new();
        headers.insert("retry-after", value.parse().unwrap());
        retry_after(&headers, UNIX_EPOCH + Duration::from_secs(now))
    }

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        assert_eq!(asked("120", 0), Some(120_000));
        assert_eq!(asked(" 0 ", 0), Some(0));
        assert_eq!(asked("Sun, 06 Nov 1994 08:49:37 GMT", 784_111_777), Some(0));
        assert_eq!(
            asked("Sun, 06 Nov 1994 08:49:37 GMT", 784_111_747),
            Some(30_000)
        );
        assert_eq!(
            asked("Thu, 29 Feb 2024 00:00:00 GMT", 1_709_164_790),
            Some(10_000)
        );
        assert_eq!(asked("Sun, 06 Nov 1994 08:49:37 GMT", 900_000_000), Some(0));
        assert_eq!(asked("-1", 0), None);
        assert_eq!(asked("soon", 0), None);
        assert_eq!(
            asked("Sun, 06 Nov 18446744073709551615 08:49:37 GMT", 0),
            None
        );
        assert_eq!(asked("Sunday, 06-Nov-94 08:49:37 GMT", 0), None);
        assert_eq!(retry_after(&hyper::HeaderMap::new(), UNIX_EPOCH), None);
    }

    #[test]
    fn the_retry_delay_starts_at_what_the_server_asked() {
        for _ in 0..200 {
            assert!(retry_delay(100, None) <= 100);
            assert!((5000..=5100).contains(&retry_delay(100, Some(5000))));
        }
        assert_eq!(retry_delay(0, Some(7)), 7);
        assert_eq!(retry_delay(100, Some(u64::MAX)), u64::MAX);
    }

    use std::future::poll_fn;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::task::Waker;
    use tokio::io::AsyncRead;

    #[test]
    fn urls_split() {
        let u = Url::parse("https://api.github.com/repos/a/b/tarball/c").unwrap();
        assert!(u.https);
        assert_eq!((u.host.as_str(), u.port), ("api.github.com", 443));
        assert_eq!(u.target, "/repos/a/b/tarball/c");
        assert_eq!(u.authority(), "api.github.com");

        let u = Url::parse("http://localhost:8080").unwrap();
        assert!(!u.https);
        assert_eq!(
            (u.host.as_str(), u.port, u.target.as_str()),
            ("localhost", 8080, "/")
        );
        assert_eq!(u.authority(), "localhost:8080");

        let u =
            Url::parse("https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz?sha=d")
                .unwrap();
        assert_eq!(
            u.target,
            "/api/v4/projects/a%2Fb/repository/archive.tar.gz?sha=d"
        );

        assert!(Url::parse("ftp://x/y").is_err());
        assert!(Url::parse("nonsense").is_err());
    }

    #[test]
    fn redirects_resolve() {
        assert_eq!(
            resolve(
                "https://api.github.com/repos/a/b/tarball/c",
                "https://codeload.github.com/a/b/tar.gz/c"
            ),
            "https://codeload.github.com/a/b/tar.gz/c"
        );
        assert_eq!(
            resolve("https://x.example/a/b?q=1", "/c/d"),
            "https://x.example/c/d"
        );
        assert_eq!(
            resolve("https://x.example/a/b", "c"),
            "https://x.example/a/c"
        );
        // a `://` in a query is not a scheme, and `.` and `..` are applied
        assert_eq!(
            resolve("https://x.example/a/b", "/ok.tar?next=http://y.invalid/x"),
            "https://x.example/ok.tar?next=http://y.invalid/x"
        );
        assert_eq!(
            resolve("https://x.example/a/b", "../ok.tar"),
            "https://x.example/ok.tar"
        );
        assert_eq!(
            resolve("https://x.example/a/b", "./d/"),
            "https://x.example/a/d/"
        );
    }

    #[test]
    fn redirects_keep_credentials_only_on_the_same_origin() {
        let u = |s: &str| Url::parse(s).unwrap();
        let first = u("https://api.github.com/a");
        assert_eq!(
            redirect(&first, &first, &u("https://API.github.com/b")),
            Ok(true)
        );
        let other = u("https://codeload.github.com/b");
        assert_eq!(redirect(&first, &first, &other), Ok(false));
        assert_eq!(
            redirect(&first, &other, &u("https://api.github.com/c")),
            Ok(true)
        );
        assert_eq!(
            redirect(&first, &first, &u("https://api.github.com:8443/")),
            Ok(false)
        );
        assert!(redirect(&first, &first, &u("http://api.github.com/b")).is_err());
        let plain = u("http://x.example/a");
        assert_eq!(
            redirect(&plain, &plain, &u("https://x.example/a")),
            Ok(false)
        );
    }

    /// The runtime thread blocks past the limit, as SIGSTOP or a busy host
    /// would hold it, with no reactor turn in between: bytes waiting in the
    /// kernel are no stall, and an empty socket is one.
    #[test]
    fn time_the_reader_did_not_run_is_no_stall() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (mut server, _) = l.accept().unwrap();
            client.set_nonblocking(true).unwrap();
            let limit = Duration::from_millis(1);
            let mut w = Watched {
                tcp: tokio::net::TcpStream::from_std(client).unwrap(),
                limit: Some(limit),
                wait: None,
            };
            let read = |w: &mut Watched, cx: &mut Context<'_>| {
                let mut buf = [0u8; 8];
                let mut rb = tokio::io::ReadBuf::new(&mut buf);
                Pin::new(w)
                    .poll_read(cx, &mut rb)
                    .map_ok(|()| rb.filled().to_vec())
            };
            let poll = |w: &mut Watched| read(w, &mut Context::from_waker(Waker::noop()));

            server.write_all(b"data").unwrap();
            assert!(poll(&mut w).is_pending());
            thread::sleep(limit * 2);
            assert!(poll(&mut w).is_pending());
            let got = poll_fn(|cx| read(&mut w, cx)).await.unwrap();
            assert_eq!(got, b"data");

            let e = loop {
                thread::sleep(limit * 2);
                if let Poll::Ready(r) = poll(&mut w) {
                    break r.unwrap_err();
                }
            };
            assert!(is_stall(&e), "{e}");
        });
    }
}
