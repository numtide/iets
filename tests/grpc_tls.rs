//! The `grpc://` client over TLS against an in-process server. The plaintext
//! side runs against the real nix-grpc-daemon in crates/e2e/tests/e2e_grpc.rs.
#![cfg(not(target_os = "wasi"))]

use std::env;
use std::fs;
use std::future::pending;
use std::net;
use std::path::PathBuf;
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};

use buffa::bytes::Bytes;
use connectrpc::server::{ConnectionInfo, Server};
use connectrpc::{
    ConnectError, RequestContext, Response, Router, ServiceStream, handler_fn, streaming_handler_fn,
};
use http::HeaderMap;
use iets::remote::grpc::build::{Timings, fetch_into_dir};
use iets::remote::grpc::{Client, GrpcConfig, proto};
use iets::store::path::StorePath;
use rustls::crypto::aws_lc_rs::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{NamedGroup, RootCertStore};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio_rustls::TlsAcceptor;

const SERVICE: &str = "nix.remote.NixRemote";

/// The nix sandbox sets it to a file that does not exist. Empty means the
/// roots of the machine, or the compiled-in ones.
fn usable_roots() {
    static ONCE: Once = Once::new();
    // SAFETY: std locks its own accesses, such as the one in `tempdir`. Only
    // the host name lookup reads the environment past std, and `config`, which
    // every client needs, comes here first.
    ONCE.call_once(|| unsafe { env::set_var("NIX_SSL_CERT_FILE", "") });
}

fn pem(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/grpc-tls")
        .join(name)
}

fn cert(name: &str) -> CertificateDer<'static> {
    CertificateDer::from_pem_file(pem(name)).unwrap()
}

/// Asks for a client certificate that the test CA signed.
fn acceptor() -> TlsAcceptor {
    let provider = Arc::new(default_provider());
    let mut ca = RootCertStore::empty();
    ca.add(cert("ca.pem")).unwrap();
    let clients = WebPkiClientVerifier::builder_with_provider(Arc::new(ca), Arc::clone(&provider))
        .build()
        .unwrap();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(clients)
        .with_single_cert(
            vec![cert("server.pem")],
            PrivateKeyDer::from_pem_file(pem("server.key")).unwrap(),
        )
        .unwrap();
    tls.alpn_protocols = vec![b"h2".to_vec()];
    TlsAcceptor::from(Arc::new(tls))
}

struct Farm {
    port: u16,
    /// The headers of each `StoreInfo`.
    seen: Arc<Mutex<Vec<HeaderMap>>>,
    /// The key exchange of each connection.
    groups: Arc<Mutex<Vec<NamedGroup>>>,
    _rt: Runtime,
}

/// A farm whose first `unavailable` `StoreInfo` calls fail as a balancer with
/// no backend does, and whose `FetchNars` sends `frame`.
fn farm(unavailable: usize, frame: Vec<u8>) -> Farm {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let left = Arc::new(AtomicUsize::new(unavailable));
    let info = handler_fn(move |ctx: RequestContext, _: proto::StoreInfoRequest| {
        log.lock().unwrap().push(ctx.headers().clone());
        let fail = left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        async move {
            if fail {
                return Err(ConnectError::unavailable("no healthy upstream"));
            }
            Ok(Response::new(proto::StoreInfoReply {
                trusted: Some(true),
            }))
        }
    });
    let frame = Bytes::from(frame);
    let nars = streaming_handler_fn(move |_: RequestContext, _: proto::FetchNarsRequest| {
        let frame = proto::NarFrame {
            path_index: 0,
            data: frame.clone(),
            eof: true,
        };
        async move {
            let frames: ServiceStream<proto::NarFrame> =
                Box::pin(futures::stream::iter([Ok(frame)]));
            Ok(Response::new(frames))
        }
    });
    let router = Router::new()
        .route::<_, _, proto::StoreInfoReply>(SERVICE, "StoreInfo", info)
        .route_server_stream::<_, _, proto::NarFrame>(SERVICE, "FetchNars", nars);

    let rt = Runtime::new().unwrap();
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (server, tls) = (Server::new(router), acceptor());
    let groups = Arc::new(Mutex::new(Vec::new()));
    let agreed = Arc::clone(&groups);
    rt.spawn(async move {
        while let Ok((io, _)) = listener.accept().await {
            if let Ok(io) = tls.accept(io).await {
                let group = io.get_ref().1.negotiated_key_exchange_group().unwrap();
                agreed.lock().unwrap().push(group.name());
                tokio::spawn(server.serve_connection(io, ConnectionInfo::new(), pending()));
            }
        }
    });
    Farm {
        port,
        seen,
        groups,
        _rt: rt,
    }
}

fn config(port: u16, query: &str) -> GrpcConfig {
    usable_roots();
    let url = format!("grpc://localhost:{port}?connect-timeout=10{query}");
    GrpcConfig::parse(&url, "x86_64-linux").unwrap().unwrap()
}

fn mtls() -> String {
    format!(
        "&ca-cert={}&client-cert={}&client-key={}",
        pem("ca.pem").display(),
        pem("client.pem").display(),
        pem("client.key").display()
    )
}

fn open_err(cfg: &GrpcConfig) -> String {
    Client::open(cfg).err().expect("no connection").to_string()
}

#[test]
fn mtls_with_a_token_survives_a_restarting_balancer() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    fs::write(&token, "s3cret\n").unwrap();
    let farm = farm(1, Vec::new());
    let c = Client::open(&config(
        farm.port,
        &format!("{}&token-file={}", mtls(), token.display()),
    ))
    .unwrap();
    assert_eq!(c.info.trusted, Some(true));
    let seen = farm.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for h in seen.iter() {
        assert_eq!(h["authorization"], "Bearer s3cret");
        assert_eq!(h["x-nix-system"], "x86_64-linux");
        assert!(h["user-agent"].to_str().unwrap().starts_with("iets/"));
    }
    let groups = farm.groups.lock().unwrap();
    assert!(!groups.is_empty());
    // post-quantum
    assert!(groups.iter().all(|g| *g == NamedGroup::X25519MLKEM768));
}

/// The tests run with whatever roots the machine has, never the test CA.
#[test]
fn an_unknown_ca_is_named_as_a_certificate_problem() {
    let farm = farm(0, Vec::new());
    let e = open_err(&config(farm.port, ""));
    assert!(e.contains("UnknownIssuer"), "{e}");
    assert!(e.contains("hint: TLS handshake failed"), "{e}");
}

#[test]
fn an_unreachable_server_is_not_a_certificate_problem() {
    usable_roots();
    // accepts on TCP and never answers the TLS handshake
    let stalled = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = |l: &net::TcpListener| l.local_addr().unwrap().port();
    let urls = [
        format!("localhost:{}?connect-timeout=1", port(&stalled)),
        format!("localhost:{}", port(&closed)),
        format!("localhost:{}?insecure=1", port(&closed)),
        "no-such-host.invalid:1".to_string(),
    ];
    drop(closed);
    for url in urls {
        let cfg = GrpcConfig::parse(&format!("grpc://{url}"), "x86_64-linux");
        let e = open_err(&cfg.unwrap().unwrap());
        assert!(e.contains("not a certificate problem"), "{e}");
    }
}

fn nar_of_file(contents: &[u8]) -> Vec<u8> {
    let mut nar = Vec::new();
    for s in [
        &b"nix-archive-1"[..],
        b"(",
        b"type",
        b"regular",
        b"contents",
        contents,
        b")",
    ] {
        nar.extend((s.len() as u64).to_le_bytes());
        nar.extend(s);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

#[test]
fn a_nar_frame_may_exceed_the_default_message_limit() {
    // random, so that zstd cannot shrink it
    let mut contents = vec![0; 5 << 20];
    aws_lc_rs::rand::fill(&mut contents).unwrap();
    let frame = zstd::encode_all(&nar_of_file(&contents)[..], 1).unwrap();
    assert!(frame.len() > 4 << 20);
    let farm = farm(0, frame);
    let mut c = Client::open(&config(farm.port, &mtls())).unwrap();
    let path = StorePath::from_base_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x").unwrap();
    let dir = tempfile::tempdir().unwrap();
    fetch_into_dir(
        &mut c,
        slice::from_ref(&path),
        dir.path(),
        &mut Timings::default(),
    )
    .unwrap();
    assert!(fs::read(dir.path().join(path.base_name())).unwrap() == contents);
}
