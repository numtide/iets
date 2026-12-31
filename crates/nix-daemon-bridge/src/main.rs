#![forbid(unsafe_code)]

use std::process::ExitCode;

#[cfg(not(target_os = "wasi"))]
mod build;
#[cfg(not(target_os = "wasi"))]
mod codec;
#[cfg(not(target_os = "wasi"))]
mod daemon;
#[cfg(not(target_os = "wasi"))]
mod store;

#[cfg(target_os = "wasi")]
fn main() -> ExitCode {
    eprintln!("iets-nix-daemon-bridge is not supported on WASI");
    ExitCode::FAILURE
}

#[cfg(not(target_os = "wasi"))]
fn main() -> ExitCode {
    app::main()
}

#[cfg(not(target_os = "wasi"))]
mod app {
    use std::net::SocketAddr;
    #[cfg(unix)]
    use std::os::unix::fs::FileTypeExt;
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::slice;
    use std::sync::Arc;
    use std::time::Duration;
    use std::{env, fs, io};

    use connectrpc::{
        CompressionRegistry, ConnectError, ConnectRpcService, Interceptor, Limits, RequestHead,
        Router, ZstdProvider, async_trait,
    };
    use http::header::AUTHORIZATION;
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use hyper_util::server::conn::auto::Builder as AutoBuilder;
    use hyper_util::server::graceful::GracefulShutdown;
    use hyper_util::service::TowerToHyperService;
    use iets_core::remote::rpc::build_proto::BuildServiceExt;
    use iets_core::remote::rpc::store_proto::StoreServiceExt;
    use iets_core::remote::rpc::{
        H2_CONN_WINDOW_BYTES, H2_MAX_FRAME_BYTES, H2_STREAM_WINDOW_BYTES, MAX_FRAME_BYTES,
        ZSTD_LEVEL, read_bearer_token,
    };
    use iets_core::remote::worker::{Transport, default_socket};
    use iets_core::sys::errno::is_resource_exhausted;
    use subtle::ConstantTimeEq;
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::net::TcpListener;
    #[cfg(unix)]
    use tokio::net::UnixListener;
    use tokio::runtime::Builder as RuntimeBuilder;
    #[cfg(not(unix))]
    use tokio::signal::ctrl_c;
    #[cfg(unix)]
    use tokio::signal::unix::{Signal, SignalKind, signal};
    use tokio::task::JoinSet;
    use tokio::time::{sleep, timeout};

    use crate::build::BridgeBuilder;
    use crate::daemon::DaemonPool;
    use crate::store::{BridgeStore, LocalPathPolicy};

    const USAGE: &str = "\
Usage: iets-nix-daemon-bridge --listen <URL> [OPTIONS]

Options:
  --listen <URL>          Listen on unix:///path or http://host:port (repeatable)
  --daemon-socket <PATH>  Path to nix-daemon Unix socket
  --token-file <PATH>     Require Bearer token read from PATH (required for
                          non-loopback http:// listeners)
  --store-only            Serve only nix.store.v1.StoreService
  --build-only            Serve only nix.build.v1.BuildService
  --no-local-paths        Disable local_hint on Unix socket listeners
  --no-local-path-filter  Disable LocalPath.filter on PutObjects local_hint
  -h, --help              Print this help and exit
  -V, --version           Print version and exit
";

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum ListenAddr {
        #[cfg(unix)]
        Unix(PathBuf),
        Tcp(String),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Role {
        Both,
        StoreOnly,
        BuildOnly,
    }

    struct Config {
        listeners: Vec<ListenAddr>,
        daemon_socket: PathBuf,
        token: Option<Arc<[u8]>>,
        role: Role,
        local_paths: LocalPathPolicy,
    }

    enum Parsed {
        Run(Config),
        Help,
        Version,
    }

    struct BearerAuth {
        expected: Arc<[u8]>,
    }

    #[async_trait]
    impl Interceptor for BearerAuth {
        async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
            let Some(value) = head.header(AUTHORIZATION) else {
                return Err(ConnectError::unauthenticated(
                    "missing authorization header",
                ));
            };
            if bool::from(value.as_bytes().ct_eq(self.expected.as_ref())) {
                Ok(())
            } else {
                Err(ConnectError::unauthenticated("invalid bearer token"))
            }
        }
    }

    pub fn main() -> ExitCode {
        let args: Vec<String> = env::args().skip(1).collect();
        let cfg = match parse_args(&args) {
            Ok(Parsed::Run(cfg)) => cfg,
            Ok(Parsed::Help) => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            Ok(Parsed::Version) => {
                println!("iets-nix-daemon-bridge {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Err(msg) => {
                eprintln!("error: {msg}\n\n{USAGE}");
                return ExitCode::from(2);
            }
        };
        let rt = match RuntimeBuilder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("error: failed to start runtime: {e}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(e) = rt.block_on(serve(cfg)) {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    fn default_daemon_socket() -> PathBuf {
        if let Ok(remote) = env::var("NIX_REMOTE")
            && let Some(Transport::Unix(path)) = Transport::parse(&remote)
        {
            return path;
        }
        default_socket()
    }

    fn parse_listen(raw: &str) -> Result<ListenAddr, String> {
        if let Some(path) = raw.strip_prefix("unix://") {
            if path.is_empty() {
                return Err("unix:// listen URL is missing a socket path".into());
            }
            #[cfg(unix)]
            return Ok(ListenAddr::Unix(PathBuf::from(path)));
            #[cfg(not(unix))]
            return Err("unix:// listeners are only supported on Unix".into());
        }
        if let Some(addr) = raw.strip_prefix("http://") {
            let addr = addr.trim_end_matches('/');
            if addr.is_empty() || addr.contains('/') {
                return Err(format!("invalid http:// listen address '{raw}'"));
            }
            return Ok(ListenAddr::Tcp(addr.to_string()));
        }
        Err(format!(
            "unsupported --listen URL '{raw}'; expected unix:///path or http://host:port"
        ))
    }

    fn parse_args(args: &[String]) -> Result<Parsed, String> {
        let mut listeners = Vec::new();
        let mut daemon_socket = None;
        let mut token_file = None;
        let mut store_only = false;
        let mut build_only = false;
        let mut no_local_paths = false;
        let mut no_local_path_filter = false;

        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((k, v)) if k.starts_with("--") => (k, Some(v)),
                _ => (arg.as_str(), None),
            };
            let next_val = |iter: &mut slice::Iter<'_, String>, name: &str| match inline {
                Some(v) => Ok(v.to_string()),
                None => iter
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{name} requires a value")),
            };
            match flag {
                "-h" | "--help" => return Ok(Parsed::Help),
                "-V" | "--version" => return Ok(Parsed::Version),
                "--listen" => listeners.push(parse_listen(&next_val(&mut iter, "--listen")?)?),
                "--daemon-socket" => {
                    daemon_socket = Some(PathBuf::from(next_val(&mut iter, "--daemon-socket")?));
                }
                "--token-file" => {
                    token_file = Some(PathBuf::from(next_val(&mut iter, "--token-file")?));
                }
                "--store-only" if inline.is_none() => store_only = true,
                "--build-only" if inline.is_none() => build_only = true,
                "--no-local-paths" if inline.is_none() => no_local_paths = true,
                "--no-local-path-filter" if inline.is_none() => no_local_path_filter = true,
                _ => return Err(format!("unknown option '{arg}'")),
            }
        }

        if listeners.is_empty() {
            return Err("at least one --listen URL is required".into());
        }
        let role = match (store_only, build_only) {
            (true, true) => {
                return Err("--store-only and --build-only are mutually exclusive".into());
            }
            (true, false) => Role::StoreOnly,
            (false, true) => Role::BuildOnly,
            (false, false) => Role::Both,
        };
        let local_paths = if no_local_paths {
            LocalPathPolicy::Disabled
        } else if no_local_path_filter {
            LocalPathPolicy::Unfiltered
        } else {
            LocalPathPolicy::Filtered
        };
        let token = token_file
            .as_deref()
            .map(|p| {
                read_bearer_token(p)
                    .map(|s| Arc::from(s.into_bytes()))
                    .map_err(|e| e.to_string())
            })
            .transpose()?;
        Ok(Parsed::Run(Config {
            listeners,
            daemon_socket: daemon_socket.unwrap_or_else(default_daemon_socket),
            token,
            role,
            local_paths,
        }))
    }

    fn make_service(
        pool: &Arc<DaemonPool>,
        role: Role,
        local_paths: LocalPathPolicy,
        token: Option<&Arc<[u8]>>,
        is_unix: bool,
    ) -> ConnectRpcService<Router> {
        let mut router = Router::new();
        if matches!(role, Role::Both | Role::StoreOnly) {
            router =
                Arc::new(BridgeStore::new(Arc::clone(pool), is_unix, local_paths)).register(router);
        }
        if matches!(role, Role::Both | Role::BuildOnly) {
            router = Arc::new(BridgeBuilder::new(Arc::clone(pool))).register(router);
        }
        let limits = Limits::default()
            .with_max_request_body_size(MAX_FRAME_BYTES)
            .with_max_message_size(MAX_FRAME_BYTES)
            .with_element_memory_limit(MAX_FRAME_BYTES);
        let mut svc = ConnectRpcService::new(router).with_limits(limits);
        if !is_unix {
            svc = svc.with_compression(
                CompressionRegistry::new().register(ZstdProvider::with_level(ZSTD_LEVEL)),
            );
        }
        if let Some(expected) = token {
            svc = svc.with_interceptor(BearerAuth {
                expected: Arc::clone(expected),
            });
        }
        svc
    }

    fn http_builder() -> AutoBuilder<TokioExecutor> {
        let mut builder = AutoBuilder::new(TokioExecutor::new());
        // connectrpc 0.10's Server does not expose max_frame_size; configure
        // hyper's HTTP/2 builder directly with explicit windows to match the client.
        builder
            .http2()
            .timer(TokioTimer::new())
            .adaptive_window(false)
            .initial_stream_window_size(H2_STREAM_WINDOW_BYTES)
            .initial_connection_window_size(H2_CONN_WINDOW_BYTES)
            .max_frame_size(H2_MAX_FRAME_BYTES)
            .keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10));
        builder
    }

    const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

    struct ShutdownSignals {
        #[cfg(unix)]
        sigint: Signal,
        #[cfg(unix)]
        sigterm: Signal,
    }

    impl ShutdownSignals {
        fn install() -> io::Result<Self> {
            Ok(Self {
                #[cfg(unix)]
                sigint: signal(SignalKind::interrupt())?,
                #[cfg(unix)]
                sigterm: signal(SignalKind::terminate())?,
            })
        }

        async fn wait(&mut self) -> io::Result<()> {
            #[cfg(unix)]
            {
                tokio::select! {
                    _ = self.sigint.recv() => Ok(()),
                    _ = self.sigterm.recv() => Ok(()),
                }
            }
            #[cfg(not(unix))]
            {
                ctrl_c().await
            }
        }
    }

    #[cfg(unix)]
    fn remove_stale_socket(path: &Path) -> io::Result<()> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to remove non-socket at {}", path.display()),
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn check_tcp_auth(local: SocketAddr, has_token: bool) -> io::Result<Option<String>> {
        if has_token {
            return Ok(None);
        }
        if !local.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing unauthenticated non-loopback HTTP listener {local}; \
                     pass --token-file or bind loopback/unix://"
                ),
            ));
        }
        Ok(Some(format!(
            "iets-nix-daemon-bridge: warning: listening on http://{local} without --token-file; \
             any local user can connect"
        )))
    }

    #[cfg(unix)]
    #[derive(Default)]
    struct SocketGuard(Vec<PathBuf>);

    #[cfg(unix)]
    impl Drop for SocketGuard {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = remove_stale_socket(path);
            }
        }
    }

    /// Returns a retry delay for transient `accept` errors, or `None` when fatal.
    fn accept_retry_delay(err: &io::Error) -> Option<Duration> {
        match err.kind() {
            io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted => return Some(Duration::ZERO),
            _ => {}
        }
        if is_resource_exhausted(err) {
            return Some(ACCEPT_BACKOFF);
        }
        None
    }

    fn spawn_conn<S>(
        builder: &Arc<AutoBuilder<TokioExecutor>>,
        graceful: &GracefulShutdown,
        svc: ConnectRpcService<Router>,
        io: S,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let builder = Arc::clone(builder);
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let conn = builder.serve_connection(TokioIo::new(io), TowerToHyperService::new(svc));
            let _ = watcher.watch(conn).await;
        });
    }

    async fn serve(cfg: Config) -> io::Result<()> {
        let mut signals = ShutdownSignals::install()?;
        #[cfg(unix)]
        let mut sockets = SocketGuard::default();

        let pool = DaemonPool::new(cfg.daemon_socket);
        let builder = Arc::new(http_builder());
        let graceful = Arc::new(GracefulShutdown::new());
        let mut tasks = JoinSet::new();

        for addr in cfg.listeners {
            let builder = Arc::clone(&builder);
            let graceful = Arc::clone(&graceful);
            match addr {
                ListenAddr::Tcp(bind) => {
                    let listener = TcpListener::bind(&bind).await?;
                    if let Some(warn) = check_tcp_auth(listener.local_addr()?, cfg.token.is_some())?
                    {
                        eprintln!("{warn}");
                    }
                    let svc =
                        make_service(&pool, cfg.role, cfg.local_paths, cfg.token.as_ref(), false);
                    tasks.spawn(async move {
                        loop {
                            match listener.accept().await {
                                Ok((stream, _)) => {
                                    let _ = stream.set_nodelay(true);
                                    spawn_conn(&builder, &graceful, svc.clone(), stream);
                                }
                                Err(e) => match accept_retry_delay(&e) {
                                    Some(d) if d.is_zero() => {}
                                    Some(d) => {
                                        eprintln!("iets-nix-daemon-bridge: accept error: {e}");
                                        sleep(d).await;
                                    }
                                    None => return Err(e),
                                },
                            }
                        }
                    });
                }
                #[cfg(unix)]
                ListenAddr::Unix(path) => {
                    if let Some(parent) = path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        fs::create_dir_all(parent)?;
                    }
                    remove_stale_socket(&path)?;
                    let listener = UnixListener::bind(&path)?;
                    sockets.0.push(path);
                    let svc =
                        make_service(&pool, cfg.role, cfg.local_paths, cfg.token.as_ref(), true);
                    tasks.spawn(async move {
                        loop {
                            match listener.accept().await {
                                Ok((stream, _)) => {
                                    spawn_conn(&builder, &graceful, svc.clone(), stream);
                                }
                                Err(e) => match accept_retry_delay(&e) {
                                    Some(d) if d.is_zero() => {}
                                    Some(d) => {
                                        eprintln!("iets-nix-daemon-bridge: accept error: {e}");
                                        sleep(d).await;
                                    }
                                    None => return Err(e),
                                },
                            }
                        }
                    });
                }
            }
        }

        let outcome = tokio::select! {
            res = signals.wait() => res,
            Some(res) = tasks.join_next() => res.map_err(io::Error::other)?,
        };

        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        #[cfg(unix)]
        drop(sockets);

        // Drain in-flight connections, stopping early on timeout or a second signal.
        if let Ok(graceful) = Arc::try_unwrap(graceful) {
            tokio::select! {
                _ = timeout(SHUTDOWN_TIMEOUT, graceful.shutdown()) => {}
                _ = signals.wait() => {}
            }
        }
        outcome
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(unix)]
        use std::os::unix::net::UnixListener as StdUnixListener;

        fn s(items: &[&str]) -> Vec<String> {
            items.iter().map(|x| (*x).to_string()).collect()
        }

        #[test]
        fn parses_flags_and_rejects_conflicts() {
            assert!(parse_args(&[]).is_err());
            assert!(
                parse_args(&s(&[
                    "--listen",
                    "http://127.0.0.1:0",
                    "--store-only",
                    "--build-only"
                ]))
                .is_err()
            );
            let Parsed::Run(cfg) = parse_args(&s(&[
                "--listen=http://127.0.0.1:8080",
                "--no-local-path-filter",
                "--store-only",
            ]))
            .unwrap() else {
                panic!("expected Run");
            };
            assert_eq!(cfg.role, Role::StoreOnly);
            assert_eq!(cfg.local_paths, LocalPathPolicy::Unfiltered);
            assert_eq!(
                cfg.listeners,
                vec![ListenAddr::Tcp("127.0.0.1:8080".into())]
            );
        }

        #[cfg(unix)]
        #[test]
        fn remove_stale_socket_only_unlinks_sockets() {
            let dir = tempfile::tempdir().unwrap();
            let missing = dir.path().join("missing.sock");
            remove_stale_socket(&missing).unwrap();

            let file = dir.path().join("keep.txt");
            fs::write(&file, b"keep").unwrap();
            let err = remove_stale_socket(&file).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&file).unwrap(), b"keep");

            let sock = dir.path().join("stale.sock");
            drop(StdUnixListener::bind(&sock).unwrap());

            let link = dir.path().join("link.sock");
            symlink(&sock, &link).unwrap();
            let err = remove_stale_socket(&link).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(fs::symlink_metadata(&sock).unwrap().file_type().is_socket());

            remove_stale_socket(&sock).unwrap();
            assert!(fs::symlink_metadata(&sock).is_err());
            drop(StdUnixListener::bind(&sock).unwrap());
        }

        #[test]
        fn check_tcp_auth_enforces_token_on_non_loopback() {
            for addr in ["127.0.0.1:8080", "[::1]:8080"] {
                let sa: SocketAddr = addr.parse().unwrap();
                let warn = check_tcp_auth(sa, false).unwrap().unwrap();
                assert!(warn.contains("warning"), "{warn}");
                assert!(check_tcp_auth(sa, true).unwrap().is_none());
            }
            for addr in ["0.0.0.0:8080", "[::]:8080", "10.0.0.1:8080"] {
                let sa: SocketAddr = addr.parse().unwrap();
                let err = check_tcp_auth(sa, false).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
                assert!(check_tcp_auth(sa, true).unwrap().is_none());
            }
        }
    }
}
