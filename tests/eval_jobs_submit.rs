//! End-to-end tests of `iets eval-jobs --submit`.
#![cfg(not(target_os = "wasi"))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::future::{Future, pending};
use std::io::Cursor;
use std::mem;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use buffa::EnumValue;
use buffa::bytes::Bytes;
use connectrpc::server::{ConnectionInfo, Server};
use connectrpc::{
    ConnectError, InboundStream, Limits, RequestContext, Response, Router, ServiceResult,
    ServiceStream,
};
use flate2::Compression;
use flate2::write::GzEncoder;
use futures::StreamExt;
use iets::jobs::proto::eval_event::Event;
use iets::jobs::proto::source_node::{ContentAddress, Delivery};
use iets::jobs::proto::submit_request::Message as ReqMsg;
use iets::jobs::proto::submit_response::Message as RespMsg;
use iets::jobs::proto::{self, RunStatus, SubmissionService, SubmissionServiceExt};
use iets::remote::rpc::build_proto::{self as bp, output::Kind as OutputKind};
use iets::remote::rpc::store_proto::{
    self as sp, ContentAddressMethod, HashAlgorithm, tree_entry::Entry as TreeEntryKind,
};
use iets::store::drv::{Derivation, DerivationOutput, InputNode};
use iets::store::hash::{Hash, HashAlgo, hash_bytes, nix32_encode};
use iets::store::nar::TreeWriter;
use iets::store::path::{IngestionMethod, StorePath};
use iets::sys::internal_string;
use iets_e2e::hermetic::{Iets, bin, ok, stderr};
use rstest::rstest;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

#[derive(Clone, Copy, Default)]
enum Fault {
    #[default]
    None,
    ZeroTargetsReceipt,
    UnsetCountReceipt,
    NoReceipt,
    Unauthenticated,
    BadWaveId,
    ForceLocalHint,
    DuplicateDigest,
}

#[derive(Default)]
struct ServerBehavior {
    known_drvs: HashSet<[u8; 20]>,
    known_srcs: HashSet<[u8; 20]>,
    prefer_local_hint: bool,
    fault: Fault,
}

#[derive(Default)]
struct RecordedStream {
    auth_header: Option<String>,
    content_encoding: Option<String>,
    offers: Vec<proto::OfferNodes>,
    events: Vec<Event>,
    source_frames: BTreeMap<u32, Vec<sp::TreeEntry>>,
    source_frame_counts: BTreeMap<u32, usize>,
}

struct SharedMock {
    behavior: Arc<Mutex<ServerBehavior>>,
    streams: Arc<Mutex<Vec<RecordedStream>>>,
}

impl SubmissionService for SharedMock {
    async fn submit(
        &self,
        ctx: RequestContext,
        mut requests: InboundStream<proto::SubmitRequest>,
    ) -> ServiceResult<
        ServiceStream<impl connectrpc::Encodable<proto::SubmitResponse> + Send + use<>>,
    > {
        let (known_drvs, known_srcs, prefer_local_hint, fault) = {
            let b = self.behavior.lock().unwrap();
            (
                b.known_drvs.clone(),
                b.known_srcs.clone(),
                b.prefer_local_hint,
                b.fault,
            )
        };
        if matches!(fault, Fault::Unauthenticated) {
            return Err(ConnectError::unauthenticated("bad token"));
        }
        let auth_header = ctx
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let content_encoding = ctx
            .headers()
            .get("connect-content-encoding")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let (tx, rx) = mpsc::channel::<Result<proto::SubmitResponse, ConnectError>>(16);
        let recorded = Arc::clone(&self.streams);
        tokio::spawn(async move {
            let mut rec = RecordedStream {
                auth_header,
                content_encoding,
                ..Default::default()
            };
            let mut sources = 0u64;
            let mut builds = 0u64;
            let mut pruned = 0u64;
            let mut targets = 0u64;
            let mut errors = 0u64;
            let mut pending_streamed: Option<u32> = None;

            while let Some(item) = requests.next().await {
                let msg = match item {
                    Ok(m) => m.to_owned_message(),
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                };
                match msg.message {
                    Some(ReqMsg::OfferNodes(offer)) => {
                        let wave_id = match fault {
                            Fault::BadWaveId => offer.wave_id.map(|w| w + 99),
                            _ => offer.wave_id,
                        };
                        let mut missing_node_digests = Vec::new();
                        for n in &offer.nodes {
                            let d: [u8; 20] = n.digest.as_deref().unwrap().try_into().unwrap();
                            if !known_drvs.contains(&d) {
                                missing_node_digests.push(Bytes::copy_from_slice(&d));
                                if matches!(fault, Fault::DuplicateDigest) {
                                    missing_node_digests.push(Bytes::copy_from_slice(&d));
                                }
                            }
                        }
                        let mut missing_source_digests = Vec::new();
                        let mut local_source_digests = Vec::new();
                        for s in &offer.sources {
                            let d: [u8; 20] = s.digest.as_deref().unwrap().try_into().unwrap();
                            if known_srcs.contains(&d) {
                                continue;
                            }
                            if matches!(fault, Fault::ForceLocalHint)
                                || (prefer_local_hint && s.has_local_path == Some(true))
                            {
                                local_source_digests.push(Bytes::copy_from_slice(&d));
                            } else {
                                missing_source_digests.push(Bytes::copy_from_slice(&d));
                            }
                        }
                        rec.offers.push(*offer);
                        let resp = proto::SubmitResponse {
                            message: Some(RespMsg::RequestNodes(proto::RequestNodes {
                                wave_id,
                                missing_node_digests,
                                missing_source_digests,
                                local_source_digests,
                            })),
                        };
                        if tx.send(Ok(resp)).await.is_err() {
                            break;
                        }
                    }
                    Some(ReqMsg::EventBatch(batch)) => {
                        assert!(
                            pending_streamed.is_none(),
                            "EventBatch arrived before TreeData for {pending_streamed:?} ended"
                        );
                        for ev in batch.events {
                            let kind = ev.event.expect("EvalEvent.event");
                            match &kind {
                                Event::Source(s) => {
                                    if matches!(s.delivery, Some(Delivery::Streamed(_))) {
                                        pending_streamed = s.handle;
                                    } else {
                                        sources += 1;
                                    }
                                }
                                Event::Build(_) => builds += 1,
                                Event::Pruned(_) => pruned += 1,
                                Event::Target(_) => targets += 1,
                                Event::Error(_) => errors += 1,
                                Event::Header(_) | Event::Summary(_) => {}
                            }
                            rec.events.push(kind);
                        }
                    }
                    Some(ReqMsg::TreeData(data)) => {
                        let h = data.handle.expect("TreeData.handle");
                        assert_eq!(pending_streamed, Some(h));
                        *rec.source_frame_counts.entry(h).or_default() += 1;
                        let out = rec.source_frames.entry(h).or_default();
                        for entry in data.entries {
                            match entry.entry {
                                Some(TreeEntryKind::End(_)) => {
                                    sources += 1;
                                    pending_streamed = None;
                                }
                                Some(TreeEntryKind::Abort(_)) => {
                                    pending_streamed = None;
                                }
                                _ => {}
                            }
                            out.push(entry);
                        }
                    }
                    Some(ReqMsg::Heartbeat(_)) | None => {}
                }
            }

            // Record before sending the receipt so the stream is visible as soon
            // as the client process exits.
            recorded.lock().unwrap().push(rec);

            if !matches!(fault, Fault::NoReceipt) {
                let mut r = proto::SubmissionReceipt {
                    accepted_source_count: Some(sources),
                    accepted_build_count: Some(builds),
                    accepted_pruned_count: Some(pruned),
                    accepted_target_count: Some(targets),
                    accepted_error_count: Some(errors),
                };
                match fault {
                    Fault::ZeroTargetsReceipt => r.accepted_target_count = Some(0),
                    Fault::UnsetCountReceipt => r.accepted_pruned_count = None,
                    _ => {}
                }
                let _ = tx
                    .send(Ok(proto::SubmitResponse {
                        message: Some(RespMsg::Receipt(r)),
                    }))
                    .await;
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

struct TestServer {
    url: String,
    behavior: Arc<Mutex<ServerBehavior>>,
    streams: Arc<Mutex<Vec<RecordedStream>>>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl TestServer {
    fn spawn<F, Fut>(behavior: ServerBehavior, serve: F) -> Self
    where
        F: FnOnce(Server, std_mpsc::Sender<String>, oneshot::Receiver<()>) -> Fut + Send + 'static,
        Fut: Future<Output = ()>,
    {
        let behavior = Arc::new(Mutex::new(behavior));
        let streams = Arc::new(Mutex::new(Vec::new()));
        let svc = Arc::new(SharedMock {
            behavior: Arc::clone(&behavior),
            streams: Arc::clone(&streams),
        });
        let (url_tx, url_rx) = std_mpsc::channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let limits = Limits::default()
                .with_max_message_size(16 * 1024 * 1024)
                .with_max_request_body_size(16 * 1024 * 1024);
            let server = Server::new(svc.register(Router::new())).with_limits(limits);
            rt.block_on(serve(server, url_tx, stop_rx));
        });
        let url = url_rx.recv().unwrap();
        Self {
            url,
            behavior,
            streams,
            shutdown: Some(stop_tx),
            thread: Some(thread),
        }
    }

    fn start_http(behavior: ServerBehavior) -> Self {
        Self::spawn(behavior, |server, url_tx, mut stop_rx| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            url_tx
                .send(format!("http://{}", listener.local_addr().unwrap()))
                .unwrap();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((io, _)) = accepted else { break };
                        tokio::spawn(server.serve_connection(io, ConnectionInfo::new(), pending()));
                    }
                }
            }
        })
    }

    #[cfg(unix)]
    fn start_unix(sock: &Path, behavior: ServerBehavior) -> Self {
        let sock_buf = sock.to_path_buf();
        Self::spawn(behavior, move |server, url_tx, mut stop_rx| async move {
            let listener = tokio::net::UnixListener::bind(&sock_buf).unwrap();
            url_tx
                .send(format!("unix://{}", sock_buf.display()))
                .unwrap();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((io, _)) = accepted else { break };
                        tokio::spawn(server.serve_connection(io, ConnectionInfo::new(), pending()));
                    }
                }
            }
        })
    }

    fn take_streams(&self) -> Vec<RecordedStream> {
        mem::take(&mut *self.streams.lock().unwrap())
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Re-encodes a `TreeData` entry stream into canonical NAR bytes to verify
/// `SourceNode.nar.sha256` and `size_bytes` end-to-end.
fn entries_to_nar(entries: &[sp::TreeEntry]) -> Vec<u8> {
    enum FsNode {
        File { exec: bool, data: Vec<u8> },
        Symlink(Vec<u8>),
        Dir(BTreeMap<Vec<u8>, FsNode>),
    }
    fn insert(root: &mut FsNode, rel: &[u8], node: FsNode) {
        let mut cur = root;
        let mut parts = rel.split(|&b| b == b'/').peekable();
        while let Some(part) = parts.next() {
            let FsNode::Dir(map) = cur else {
                panic!("parent is not a directory");
            };
            if parts.peek().is_none() {
                assert!(map.insert(part.to_vec(), node).is_none(), "duplicate entry");
                return;
            }
            cur = map
                .get_mut(part)
                .expect("parent directory must precede child");
        }
    }
    fn write_node(w: &mut TreeWriter<'_>, node: &FsNode) {
        match node {
            FsNode::File { exec, data } => {
                w.regular(*exec, data.len() as u64, &mut Cursor::new(data))
                    .unwrap();
            }
            FsNode::Symlink(target) => w.symlink(target).unwrap(),
            FsNode::Dir(children) => {
                w.dir().unwrap();
                for (name, child) in children {
                    w.entry(name).unwrap();
                    write_node(w, child);
                    w.end_entry().unwrap();
                }
                w.end_dir().unwrap();
            }
        }
    }

    type OpenFile = (Option<Vec<u8>>, bool, u64, Vec<u8>);
    let mut root: Option<FsNode> = None;
    let mut open_file: Option<OpenFile> = None;
    let mut saw_end = false;
    let flush_file = |root: &mut Option<FsNode>, open: &mut Option<OpenFile>| {
        if let Some((path, exec, expected, data)) = open.take() {
            assert_eq!(data.len() as u64, expected, "file chunk length mismatch");
            let node = FsNode::File { exec, data };
            match path {
                None => assert!(root.replace(node).is_none()),
                Some(p) => insert(root.as_mut().expect("root dir"), &p, node),
            }
        }
    };

    for e in entries {
        assert!(!saw_end, "entry after TreeEnd");
        match e.entry.as_ref().expect("TreeEntry.entry") {
            TreeEntryKind::FileChunk(c) => {
                let open = open_file.as_mut().expect("FileChunk without FileEntry");
                open.3.extend_from_slice(c.data.as_deref().unwrap());
            }
            TreeEntryKind::File(f) => {
                flush_file(&mut root, &mut open_file);
                let size = f.size_bytes.expect("size_bytes");
                open_file = Some((
                    f.path.as_deref().map(<[u8]>::to_vec),
                    f.executable.expect("executable"),
                    size,
                    Vec::with_capacity(usize::try_from(size).unwrap()),
                ));
            }
            TreeEntryKind::Directory(d) => {
                flush_file(&mut root, &mut open_file);
                let node = FsNode::Dir(BTreeMap::new());
                match d.path.as_deref() {
                    None => assert!(root.replace(node).is_none()),
                    Some(p) => insert(root.as_mut().expect("root dir"), p, node),
                }
            }
            TreeEntryKind::Symlink(s) => {
                flush_file(&mut root, &mut open_file);
                let node = FsNode::Symlink(s.target.as_deref().unwrap().to_vec());
                match s.path.as_deref() {
                    None => assert!(root.replace(node).is_none()),
                    Some(p) => insert(root.as_mut().expect("root dir"), p, node),
                }
            }
            TreeEntryKind::End(_) => {
                flush_file(&mut root, &mut open_file);
                saw_end = true;
            }
            TreeEntryKind::Abort(a) => panic!("unexpected TreeAbort: {:?}", a.message),
        }
    }
    assert!(saw_end, "missing TreeEnd");
    let mut out = Vec::new();
    let mut w = TreeWriter::new(&mut out);
    w.header().unwrap();
    write_node(&mut w, root.as_ref().expect("empty source"));
    w.flush().unwrap();
    out
}

fn store_path(p: &sp::StorePath) -> StorePath {
    let digest = p.digest.as_ref().expect("store path digest");
    let name = p.name.as_deref().expect("store path name");
    assert_eq!(digest.len(), 20);
    StorePath::from_base_name(&format!("{}-{name}", nix32_encode(digest))).unwrap()
}

fn hash_algo(a: EnumValue<HashAlgorithm>) -> HashAlgo {
    match a {
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_MD5) => HashAlgo::Md5,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_SHA1) => HashAlgo::Sha1,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_SHA256) => HashAlgo::Sha256,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_SHA512) => HashAlgo::Sha512,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_BLAKE3) => HashAlgo::Blake3,
        other => panic!("unexpected hash algorithm: {other:?}"),
    }
}

fn method(m: EnumValue<ContentAddressMethod>) -> IngestionMethod {
    match m {
        EnumValue::Known(ContentAddressMethod::CONTENT_ADDRESS_METHOD_FLAT) => {
            IngestionMethod::Flat
        }
        EnumValue::Known(ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE) => {
            IngestionMethod::Recursive
        }
        EnumValue::Known(ContentAddressMethod::CONTENT_ADDRESS_METHOD_TEXT) => {
            IngestionMethod::Text
        }
        other => panic!("unexpected content address method: {other:?}"),
    }
}

fn output(drv_name: &str, o: &bp::Output) -> DerivationOutput {
    match o.kind.as_ref().expect("output kind") {
        OutputKind::InputAddressed(ia) => {
            DerivationOutput::InputAddressed(store_path(ia.store_path.as_option().unwrap()))
        }
        OutputKind::Fixed(f) => {
            let d = f.digest.as_option().unwrap();
            let got = store_path(f.store_path.as_option().unwrap());
            let out = DerivationOutput::Fixed {
                method: method(f.method.unwrap()),
                hash: Hash::from_bytes(hash_algo(d.algorithm.unwrap()), d.value.as_ref().unwrap())
                    .unwrap(),
            };
            assert_eq!(
                out.path(drv_name, o.name.as_deref().unwrap()).unwrap(),
                Some(got)
            );
            out
        }
        OutputKind::FloatingCa(ca) => DerivationOutput::CaFloating {
            method: method(ca.method.unwrap()),
            algo: hash_algo(ca.hash_algorithm.unwrap()),
        },
        OutputKind::Deferred(_) => DerivationOutput::Deferred,
    }
}

fn input(s: &bp::OutputSelection) -> InputNode {
    InputNode {
        outputs: s.outputs.iter().cloned().collect(),
        children: s
            .dynamic
            .iter()
            .map(|d| {
                (
                    d.output.clone().unwrap(),
                    input(d.selection.as_option().unwrap()),
                )
            })
            .collect(),
    }
}

fn derivation(name: String, b: &bp::BuildNode, paths: &HashMap<u32, StorePath>) -> Derivation {
    Derivation {
        outputs: b
            .outputs
            .iter()
            .map(|o| (o.name.clone().unwrap(), output(&name, o)))
            .collect(),
        name,
        input_srcs: b
            .input_source_handles
            .iter()
            .map(|h| paths[h].clone())
            .collect(),
        input_drvs: b
            .input_builds
            .iter()
            .map(|i| {
                (
                    paths[&i.handle.unwrap()].clone(),
                    input(i.selection.as_option().unwrap()),
                )
            })
            .collect(),
        platform: b.platform.clone().unwrap(),
        builder: String::from_utf8(b.builder.as_ref().unwrap().to_vec()).unwrap(),
        args: b.args.iter().map(|a| a.to_vec()).collect(),
        env: b
            .env
            .iter()
            .map(|v| {
                (
                    String::from_utf8(v.name.as_ref().unwrap().to_vec()).unwrap(),
                    v.value.as_ref().unwrap().to_vec(),
                )
            })
            .collect(),
        structured_attrs: b
            .structured_attrs_json
            .as_ref()
            .map(|s| String::from_utf8(s.to_vec()).unwrap()),
    }
}

const JOBS: &str = r#"
let
  drv = attrs: derivation ({ system = "x86_64-linux"; builder = "/bin/sh"; } // attrs);
  text = builtins.toFile "text" "names ${./src/keep}";
  empty = builtins.toFile "empty" "";
  bigText = builtins.toFile "big-text" (builtins.concatStringsSep "" (builtins.genList (_: "0123456789abcdef") 5000));
  flat = builtins.path { name = "flat"; path = ./src/keep; recursive = false; };
  fixed = drv {
    name = "fixed";
    outputHash = builtins.hashString "sha256" "";
    outputHashAlgo = "sha256";
    outputHashMode = "recursive";
  };
  floating = drv {
    name = "floating";
    __contentAddressed = true;
    outputHashAlgo = "sha256";
    outputHashMode = "recursive";
  };
  producer = drv {
    name = "produced.drv";
    __contentAddressed = true;
    outputHashAlgo = "sha256";
    outputHashMode = "text";
  };
in {
  a = drv {
    name = "a";
    args = [ "-c" text empty bigText flat ];
    outputs = [ "out" "dev" ];
    allowSubstitutes = false;
    preferLocalBuild = true;
    filtered = builtins.path {
      name = "filtered";
      path = ./src;
      filter = path: _: baseNameOf path != "drop";
    };
    inherit fixed;
  } // { meta.description = "a job"; };
  b = drv {
    name = "b";
    __structuredAttrs = true;
    requiredSystemFeatures = [ "kvm" ];
    allowSubstitutes = false;
    preferLocalBuild = true;
    inherit floating;
    dynamic = builtins.outputOf producer.outPath "out";
    recipe = builtins.unsafeDiscardOutputDependency fixed.drvPath;
  };
  broken = throw "no such job";
}
"#;

fn write_jobs(dir: &Path) {
    let src = dir.join("src");
    fs::create_dir_all(src.join("a")).unwrap();
    fs::write(src.join("keep"), "keep").unwrap();
    fs::write(src.join("drop"), "drop").unwrap();
    fs::write(src.join("empty"), "").unwrap();
    fs::write(src.join("a-b"), "dash").unwrap();
    fs::write(src.join("a/b"), "slash").unwrap();
    // > 256 KiB to exercise multi-frame FileChunk streaming.
    fs::write(src.join("large"), vec![b'x'; 300 * 1024]).unwrap();
    #[cfg(unix)]
    {
        let run = src.join("run.sh");
        fs::write(&run, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("keep", src.join("link")).unwrap();
    }
    fs::write(dir.join("jobs.nix"), JOBS).unwrap();
}

#[rstest]
fn submit_rebuilds_every_drv_and_verifies_source_nars(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let drvs = work.path().join("drvs");
    write_jobs(work.path());
    let server = TestServer::start_http(ServerBehavior::default());

    let out = ok(bin
        .cmd()
        .current_dir(work.path())
        .args([
            "eval-jobs",
            "--impure",
            "--max-memory-size",
            "0",
            "--meta",
            "--provenance",
            "--submit",
            &server.url,
            "--dump-drvs",
        ])
        .arg(&drvs)
        .arg("jobs.nix"));
    assert!(out.stdout.is_empty(), "stdout must be empty with --submit");

    let mut streams = server.take_streams();
    assert_eq!(streams.len(), 1);
    let rec = streams.pop().unwrap();
    assert_eq!(rec.content_encoding.as_deref(), Some("zstd"));

    // has_local_path is never advertised over http://.
    for offer in &rec.offers {
        for s in &offer.sources {
            assert_ne!(s.has_local_path, Some(true));
        }
    }

    assert!(matches!(
        rec.events.first(),
        Some(Event::Header(h)) if h.run_id.is_none()
            && h.producer.as_deref().is_some_and(|p| p.starts_with("iets/"))
    ));

    let mut paths = HashMap::new();
    let mut saw_inline_text = false;
    let mut saw_streamed_big_text = false;
    let mut saw_filtered_multiframe = false;
    let mut saw_drv_source = false;
    let mut rebuilt = 0usize;
    let mut targets = Vec::new();
    let mut errors = Vec::new();

    for ev in &rec.events {
        match ev {
            Event::Source(s) => {
                let h = s.handle.unwrap();
                let sp = store_path(s.store_path.as_option().unwrap());
                assert!(paths.insert(h, sp.clone()).is_none());
                match sp.name() {
                    "text" => {
                        assert!(matches!(s.delivery, Some(Delivery::InlineContent(_))));
                        assert!(matches!(
                            &s.content_address,
                            Some(ContentAddress::Text(t)) if t.reference_handles.len() == 1
                        ));
                        saw_inline_text = true;
                    }
                    "big-text" => {
                        assert!(matches!(s.delivery, Some(Delivery::Streamed(_))));
                        let nar = entries_to_nar(&rec.source_frames[&h]);
                        assert!(nar.len() > 80_000);
                        saw_streamed_big_text = true;
                    }
                    "filtered" => {
                        assert!(matches!(s.delivery, Some(Delivery::Streamed(_))));
                        assert!(rec.source_frame_counts[&h] >= 2);
                        let nar = entries_to_nar(&rec.source_frames[&h]);
                        let meta = s.nar.as_option().expect("filtered nar metadata");
                        assert_eq!(meta.size_bytes, Some(nar.len() as u64));
                        assert_eq!(
                            meta.sha256.as_deref(),
                            Some(hash_bytes(HashAlgo::Sha256, &nar).bytes())
                        );
                        saw_filtered_multiframe = true;
                    }
                    "fixed.drv" => {
                        assert!(matches!(s.delivery, Some(Delivery::InlineContent(_))));
                        saw_drv_source = true;
                    }
                    _ => {
                        if matches!(s.delivery, Some(Delivery::Streamed(_)))
                            && let Some(meta) = s.nar.as_option()
                        {
                            let nar = entries_to_nar(&rec.source_frames[&h]);
                            assert_eq!(meta.size_bytes, Some(nar.len() as u64));
                            assert_eq!(
                                meta.sha256.as_deref(),
                                Some(hash_bytes(HashAlgo::Sha256, &nar).bytes())
                            );
                        }
                    }
                }
            }
            Event::Build(b) => {
                let h = b.handle.unwrap();
                let sp = store_path(b.derivation_path.as_option().unwrap());
                assert!(paths.insert(h, sp.clone()).is_none());
                let name = sp.name().strip_suffix(".drv").unwrap().to_string();
                let got = derivation(name, b, &paths);
                let disk = fs::read(drvs.join(sp.base_name())).unwrap();
                let rebuilt_aterm = got.with_aterm(<[u8]>::to_vec).unwrap();
                assert_eq!(rebuilt_aterm, disk, "ATerm mismatch for {sp}");
                rebuilt += 1;
            }
            Event::Target(t) => {
                assert!(paths.contains_key(&t.handle.unwrap()));
                if t.attr_path == ["a"] {
                    assert!(t.meta_json.as_deref().is_some_and(|m| m.contains("a job")));
                    assert!(t.position.is_set());
                }
                targets.push(t.attr_path.clone());
            }
            Event::Error(e) => errors.push(e.attr_path.clone()),
            _ => {}
        }
    }

    assert!(saw_inline_text && saw_streamed_big_text && saw_filtered_multiframe && saw_drv_source);
    assert_eq!(rebuilt, 5);
    assert_eq!(targets, vec![vec!["a"], vec!["b"]]);
    assert_eq!(errors, vec![vec!["broken"]]);
    assert!(matches!(
        rec.events.last(),
        Some(Event::Summary(s))
            if s.status == Some(RunStatus::RUN_STATUS_COMPLETE.into())
                && s.build_count == Some(5)
                && s.pruned_count == Some(0)
                && s.target_count == Some(2)
                && s.error_count == Some(1)
    ));
}

#[rstest]
fn submit_streams_fetched_tarball_from_input_store(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let pkg = work.path().join("pkg");
    fs::create_dir_all(pkg.join("sub")).unwrap();
    fs::write(pkg.join("hello.txt"), "from tarball").unwrap();
    fs::write(pkg.join("sub/nested.txt"), "nested").unwrap();
    let tarball = work.path().join("pkg.tar.gz");
    let enc = GzEncoder::new(fs::File::create(&tarball).unwrap(), Compression::fast());
    let mut archive = tar::Builder::new(enc);
    archive.append_dir_all("pkg", &pkg).unwrap();
    archive.into_inner().unwrap().finish().unwrap();

    let server = TestServer::start_http(ServerBehavior::default());
    let expr = format!(
        r#"{{ a = derivation {{ name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; src = builtins.fetchTarball "file://{}"; }}; }}"#,
        internal_string(&tarball)
    );
    ok(bin.cmd().args([
        "eval-jobs",
        "--impure",
        "--max-memory-size",
        "0",
        "--submit",
        &server.url,
        "--expr",
        &expr,
    ]));
    let rec = server.take_streams().pop().unwrap();
    let src = rec
        .events
        .iter()
        .find_map(|e| match e {
            Event::Source(s) => Some(s),
            _ => None,
        })
        .expect("fetched tarball source");
    assert!(matches!(src.delivery, Some(Delivery::Streamed(_))));
    let nar = entries_to_nar(&rec.source_frames[&src.handle.unwrap()]);
    let meta = src.nar.as_option().expect("tarball nar metadata");
    assert_eq!(meta.size_bytes, Some(nar.len() as u64));
    assert_eq!(
        meta.sha256.as_deref(),
        Some(hash_bytes(HashAlgo::Sha256, &nar).bytes())
    );
}

#[rstest]
fn submit_prunes_known_derivations_and_sources(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("data.txt"), "hello").unwrap();
    fs::write(
        work.path().join("jobs.nix"),
        r#"
        let
          drv = attrs: derivation ({ system = "x86_64-linux"; builder = "/bin/sh"; } // attrs);
          leaf = drv { name = "leaf"; };
          mid = drv { name = "mid"; inherit leaf; };
        in {
          top = drv { name = "top"; inherit mid; src = ./data.txt; };
        }
        "#,
    )
    .unwrap();
    let server = TestServer::start_http(ServerBehavior::default());

    // First run populates known digests for `mid` and `data.txt`.
    ok(bin.cmd().current_dir(work.path()).args([
        "eval-jobs",
        "--impure",
        "--max-memory-size",
        "0",
        "--submit",
        &server.url,
        "jobs.nix",
    ]));
    let first = server.take_streams().pop().unwrap();
    let mut mid_digest = None;
    let mut leaf_digest = None;
    let mut src_digest = None;
    for ev in &first.events {
        match ev {
            Event::Build(b) => {
                let p = b.derivation_path.as_option().unwrap();
                let d: [u8; 20] = p.digest.as_deref().unwrap().try_into().unwrap();
                match p.name.as_deref() {
                    Some("mid.drv") => mid_digest = Some(d),
                    Some("leaf.drv") => leaf_digest = Some(d),
                    _ => {}
                }
            }
            Event::Source(s) => {
                let p = s.store_path.as_option().unwrap();
                if p.name.as_deref() == Some("data.txt") {
                    src_digest = Some(p.digest.as_deref().unwrap().try_into().unwrap());
                }
            }
            _ => {}
        }
    }
    let (mid_digest, leaf_digest, src_digest) = (
        mid_digest.unwrap(),
        leaf_digest.unwrap(),
        src_digest.unwrap(),
    );

    {
        let mut b = server.behavior.lock().unwrap();
        b.known_drvs.insert(mid_digest);
        b.known_srcs.insert(src_digest);
    }

    ok(bin.cmd().current_dir(work.path()).args([
        "eval-jobs",
        "--impure",
        "--max-memory-size",
        "0",
        "--submit",
        &server.url,
        "jobs.nix",
    ]));
    let second = server.take_streams().pop().unwrap();

    // `leaf` is strictly below pruned `mid`, so it is never offered or emitted.
    for offer in &second.offers {
        assert!(
            offer
                .nodes
                .iter()
                .all(|n| n.digest.as_deref() != Some(&leaf_digest))
        );
    }
    assert!(second.source_frames.is_empty());
    let builds: Vec<_> = second
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Build(b) => b.derivation_path.as_option().unwrap().name.clone(),
            _ => None,
        })
        .collect();
    let pruned: Vec<_> = second
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Pruned(p) => p.derivation_path.as_option().unwrap().name.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(builds, vec!["top.drv"]);
    assert_eq!(pruned, vec!["mid.drv"]);
    assert!(second.events.iter().any(|e| matches!(
        e,
        Event::Source(s) if s.delivery.is_none()
    )));
}

#[cfg(unix)]
#[rstest]
fn submit_unix_socket_local_hint_and_bearer_token(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    write_jobs(work.path());
    let sock = work.path().join("submit.sock");
    let token_file = work.path().join("token");
    fs::write(&token_file, "secret-bearer-token\n").unwrap();

    let server = TestServer::start_unix(
        &sock,
        ServerBehavior {
            prefer_local_hint: true,
            ..Default::default()
        },
    );
    let url = format!("{}?token-file={}", server.url, token_file.display());
    ok(bin.cmd().current_dir(work.path()).args([
        "eval-jobs",
        "--impure",
        "--max-memory-size",
        "0",
        "--submit",
        &url,
        "jobs.nix",
    ]));

    let rec = server.take_streams().pop().unwrap();
    assert_eq!(rec.content_encoding, None);
    assert_eq!(
        rec.auth_header.as_deref(),
        Some("Bearer secret-bearer-token")
    );
    let filtered = rec
        .events
        .iter()
        .find_map(|e| match e {
            Event::Source(s)
                if s.store_path.as_option().unwrap().name.as_deref() == Some("filtered") =>
            {
                Some(s)
            }
            _ => None,
        })
        .expect("filtered source");
    assert!(!rec.source_frames.contains_key(&filtered.handle.unwrap()));
    let Some(Delivery::LocalHint(hint)) = &filtered.delivery else {
        panic!("expected LocalHint, got {:?}", filtered.delivery);
    };
    let paths: Vec<&[u8]> = hint
        .filter
        .as_option()
        .expect("PathFilter")
        .paths
        .iter()
        .map(Bytes::as_ref)
        .collect();
    // Strictly raw-byte sorted: "a-b" (0x2d) precedes "a/b" (0x2f).
    assert!(paths.windows(2).all(|w| w[0] < w[1]), "{paths:?}");
    let pos_dash = paths.iter().position(|&p| p == b"a-b").unwrap();
    let pos_slash = paths.iter().position(|&p| p == b"a/b").unwrap();
    assert!(pos_dash < pos_slash);
    assert!(!paths.contains(&&b"drop"[..]));
}

#[rstest]
#[case(Fault::ZeroTargetsReceipt, "0", "receipt mismatch")]
#[case(Fault::UnsetCountReceipt, "0", "receipt mismatch")]
#[case(Fault::NoReceipt, "0", "without a SubmissionReceipt")]
#[case(Fault::ZeroTargetsReceipt, "4096", "receipt mismatch")]
fn submit_rejects_bad_or_missing_receipt(
    bin: Iets,
    #[case] fault: Fault,
    #[case] max_mem: &str,
    #[case] expected: &str,
) {
    let server = TestServer::start_http(ServerBehavior {
        fault,
        ..Default::default()
    });
    let o = bin
        .cmd()
        .args([
            "eval-jobs",
            "--impure",
            "--max-memory-size",
            max_mem,
            "--submit",
            &server.url,
            "--expr",
            r#"{ a = derivation { name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; }; }"#,
        ])
        .output()
        .unwrap();
    assert!(!o.status.success(), "must fail on bad receipt");
    assert!(stderr(&o).contains(expected), "{}", stderr(&o));
}

#[rstest]
fn submit_multi_process_max_memory_shares_run_id(bin: Iets) {
    let server = TestServer::start_http(ServerBehavior::default());
    let expr = r#"
      builtins.listToAttrs (builtins.genList (i: {
        name = "j${toString i}";
        value = derivation { name = "j${toString i}"; system = "x86_64-linux"; builder = "/bin/sh"; };
      }) 8)
    "#;
    let out = ok(bin.cmd().args([
        "eval-jobs",
        "--impure",
        "--workers",
        "2",
        "--max-memory-size",
        "1",
        "--submit",
        &server.url,
        "--expr",
        expr,
    ]));
    assert!(out.stdout.is_empty());

    let streams = server.take_streams();
    assert!(
        streams.len() >= 3,
        "expected worker streams + closing stream, got {}",
        streams.len()
    );
    let mut run_ids = HashSet::new();
    let mut targets = HashSet::new();
    for (idx, s) in streams.iter().enumerate() {
        let Some(Event::Header(h)) = s.events.first() else {
            panic!("missing header");
        };
        let rid = h.run_id.as_deref().expect("shared run_id");
        assert_eq!(rid.len(), 16);
        run_ids.insert(rid.to_vec());
        for ev in &s.events {
            if let Event::Target(t) = ev {
                assert!(targets.insert(t.attr_path.clone()));
            }
        }
        let Some(Event::Summary(sum)) = s.events.last() else {
            panic!("missing summary");
        };
        if idx + 1 == streams.len() {
            assert_eq!(sum.status, Some(RunStatus::RUN_STATUS_COMPLETE.into()));
            assert_eq!(sum.target_count, Some(0));
        } else {
            assert_eq!(sum.status, Some(RunStatus::RUN_STATUS_PARTIAL.into()));
        }
    }
    assert_eq!(run_ids.len(), 1);
    assert_eq!(targets.len(), 8);
}

#[rstest]
#[case("0")]
#[case("4096")]
fn submit_fatal_walk_error_marks_run_failed(bin: Iets, #[case] max_mem: &str) {
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("jobs.nix"), b"{ \"\xff\" = null; }").unwrap();
    let server = TestServer::start_http(ServerBehavior::default());
    let o = bin
        .cmd()
        .current_dir(work.path())
        .args([
            "eval-jobs",
            "--impure",
            "--max-memory-size",
            max_mem,
            "--submit",
            &server.url,
            "jobs.nix",
        ])
        .output()
        .unwrap();
    assert!(!o.status.success());
    let streams = server.take_streams();
    let last = streams.last().expect("closing stream");
    assert!(
        last.events
            .iter()
            .any(|e| matches!(e, Event::Error(err) if err.fatal == Some(true)))
    );
    assert!(matches!(
        last.events.last(),
        Some(Event::Summary(s)) if s.status == Some(RunStatus::RUN_STATUS_FAILED.into())
    ));
}

#[rstest]
fn submit_pure_eval_refuses_host_store_drv(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let store = internal_string(&work.path().join("store"));
    let server = TestServer::start_http(ServerBehavior::default());
    ok(bin
        .cmd()
        .env("NIX_STORE_DIR", &store)
        .args([
            "eval-jobs",
            "--impure",
            "--max-memory-size",
            "0",
            "--submit",
            &server.url,
            "--dump-drvs",
        ])
        .arg(work.path().join("store"))
        .args([
            "--expr",
            r#"derivation { name = "secret"; system = "x"; builder = "/bin/sh"; token = "do-not-leak"; }"#,
        ]));
    let seed = server.take_streams().pop().unwrap();
    let secret_sp = seed
        .events
        .iter()
        .find_map(|e| match e {
            Event::Build(b) => Some(store_path(b.derivation_path.as_option().unwrap())),
            _ => None,
        })
        .unwrap();
    let secret_full = format!("{store}/{}", secret_sp.base_name());

    ok(bin
        .cmd()
        .env("NIX_STORE_DIR", &store)
        .args([
            "eval-jobs",
            "--max-memory-size",
            "0",
            "--submit",
            &server.url,
            "--argstr",
            "drv",
            &secret_full,
            "--expr",
            r#"{ drv }: { leak = { type = "derivation"; name = "secret"; system = "x"; drvPath = drv; outPath = "${drv}"; }; }"#,
        ]));
    let rec = server.take_streams().pop().unwrap();
    assert!(!rec.events.iter().any(|e| matches!(e, Event::Build(_))));
    assert!(rec.events.iter().any(|e| matches!(
        e,
        Event::Error(err) if err.attr_path == ["leak"]
            && err.message.as_deref().is_some_and(|m| m.contains("forbidden in pure evaluation mode"))
    )));
}

#[rstest]
fn submit_pipelines_large_offer_wave(bin: Iets) {
    let server = TestServer::start_http(ServerBehavior::default());
    // One root depending on 1,100 leaves forces a single level above MAX_OFFER_ITEMS (1,024).
    let expr = r#"
      let
        leaves = builtins.genList (i:
          derivation { name = "l${toString i}"; system = "x86_64-linux"; builder = "/bin/sh"; }
        ) 1100;
      in {
        root = derivation {
          name = "root";
          system = "x86_64-linux";
          builder = "/bin/sh";
          deps = leaves;
        };
      }
    "#;
    ok(bin.cmd().args([
        "eval-jobs",
        "--impure",
        "--max-memory-size",
        "0",
        "--submit",
        &server.url,
        "--expr",
        expr,
    ]));
    let rec = server.take_streams().pop().unwrap();
    // Wave 1 offers `root`; waves 2 and 3 split the 1,100 leaves.
    assert!(rec.offers.len() >= 3, "got {} offers", rec.offers.len());
    assert!(matches!(
        rec.events.last(),
        Some(Event::Summary(s))
            if s.status == Some(RunStatus::RUN_STATUS_COMPLETE.into())
                && s.build_count == Some(1101)
                && s.target_count == Some(1)
    ));
}

#[rstest]
fn submit_ignores_cached_json_run(bin: Iets) {
    let server = TestServer::start_http(ServerBehavior::default());
    let job = r#"derivation { name = "a"; system = "x"; builder = "/bin/sh"; }"#;
    ok(bin.cmd().args([
        "eval-jobs",
        "--impure",
        "--no-instantiate",
        "--max-memory-size",
        "0",
        "--expr",
        job,
    ]));
    let out = ok(bin.cmd().args([
        "eval-jobs",
        "--impure",
        "--max-memory-size",
        "0",
        "--submit",
        &server.url,
        "--expr",
        job,
    ]));
    assert!(out.stdout.is_empty());
    let rec = server.take_streams().pop().unwrap();
    assert!(rec.events.iter().any(|e| matches!(e, Event::Target(_))));
}

#[rstest]
#[case(Fault::Unauthenticated, "bad token")]
#[case(Fault::BadWaveId, "wave_id mismatch")]
#[case(Fault::ForceLocalHint, "without has_local_path")]
#[case(Fault::DuplicateDigest, "duplicate digest")]
fn submit_surfaces_server_and_protocol_errors(
    bin: Iets,
    #[case] fault: Fault,
    #[case] expected: &str,
) {
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("f"), "hi").unwrap();
    fs::write(
        work.path().join("jobs.nix"),
        r#"{ a = derivation { name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; src = ./f; }; }"#,
    )
    .unwrap();
    let server = TestServer::start_http(ServerBehavior {
        fault,
        ..Default::default()
    });
    let o = bin
        .cmd()
        .current_dir(work.path())
        .args([
            "eval-jobs",
            "--impure",
            "--max-memory-size",
            "0",
            "--submit",
            &server.url,
            "jobs.nix",
        ])
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(stderr(&o).contains(expected), "{}", stderr(&o));
}

#[rstest]
#[case(&["--submit", "http://127.0.0.1:1", "--apply", "x: { }"], "--apply")]
#[case(&["--submit", "http://127.0.0.1:1", "--constituents"], "--submit is incompatible with: --constituents")]
#[case(&["--submit", "http://u:p@127.0.0.1:1"], "cleartext http://")]
#[case(&["--submit", "http://127.0.0.1:1?token-file=/no"], "cleartext http://")]
#[case(&["--format", "proto"], "--format")]
fn submit_refuses_invalid_flags_before_reading_stdin(
    bin: Iets,
    #[case] flags: &[&str],
    #[case] message: &str,
) {
    let mut child = bin
        .cmd()
        .args(["eval-jobs", "--arg-from-stdin", "x", "--expr", "{ x }: { }"])
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Hold stdin open without writing; validation must exit without reading it.
    let _stdin = child.stdin.take();
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
    assert!(stderr(&o).contains(message), "{}", stderr(&o));
}
