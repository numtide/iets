//! End-to-end tests for the typed ConnectRPC + Buffa ATerm-less instantiation
//! protocol (`iets.eval.v1`) across `eval-jobs` and `plumbing resolve` stdout
//! streaming and live bidirectional ConnectRPC submission with subgraph pruning.
#![cfg(not(target_os = "wasi"))]

mod hermetic;

use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Cursor, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::process::Stdio;
use std::str;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use buffa::EnumValue;
use buffa::view::MessageView;
use connectrpc::server::Server;
use connectrpc::{
    ConnectError, ConnectRpcService, InboundStream, RequestContext, Response, Router,
    ServiceResult, ServiceStream,
};
use hermetic::bin;
use iets::api::proto::eval_options_fingerprint;
use iets::api::{ArgKind, EvalArgs, Input};
use iets::config::Config;
use iets::eval::{EvalConfig, Evaluator};
use iets::jobs::Opts;
use iets::proto::client::prepare_submit_endpoint;
use iets::proto::lower::{DIGEST_LEN, LowerState, lower_build_node, store_path_from_proto};
use iets::proto::pb::iets::eval::v1::{
    self as pb, BuildNode, EvalEvent, EvalSubmissionService, EvalSubmissionServiceExt, PrunedNode,
    RequestNodes, SourceNode, SubmissionReceipt, SubmitRequest, SubmitResponse, eval_event,
    submit_request, submit_response,
};
use iets::proto::stream::read_proto_frame;
use iets::session::Session;
use iets::store::drv::{Derivation, DerivationOutput};
use iets::store::path::StorePath;
use tar::Builder as TarBuilder;
use tempfile::tempdir;
use tokio::runtime::Builder;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use url::form_urlencoded::Serializer;

/// `p` as Nix writes it: forward slashes, with a Windows drive as the
/// first component.
fn nix_native(p: &Path) -> String {
    let p = p.display().to_string();
    let p = if cfg!(windows) {
        p.replace('\\', "/")
    } else {
        p
    };
    if p.starts_with('/') {
        p
    } else {
        format!("/{p}")
    }
}

/// `s` inside a Nix string literal: a quote, a backslash or `${` in a
/// temporary directory's name is text, not syntax.
fn nix_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${")
}

/// A Nix expression for the path `p`. A path literal cannot hold the colon
/// of a Windows drive, so it is built from a string.
fn nix_path(p: &Path) -> String {
    format!(r#"(/. + "{}")"#, nix_string(&nix_native(p)))
}

/// `?token-file=` for `p`, form-encoded as the client decodes it: a `+` or
/// a space in the path stays itself.
fn token_file_query(p: &Path) -> String {
    Serializer::new(String::new())
        .append_pair("token-file", &p.display().to_string())
        .finish()
}

/// One connection to a local listener, taken without blocking the test on a
/// child that fails before it dials: [`Accepted::connected`] stops the
/// polling `accept` and says whether the child came.
struct Accepted {
    done: Arc<AtomicBool>,
    thread: thread::JoinHandle<bool>,
}

impl Accepted {
    /// Accepts one connection on `listener` and holds it for `hold`.
    fn spawn(listener: TcpListener, hold: Duration) -> Accepted {
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let done = Arc::new(AtomicBool::new(false));
        let after = done.clone();
        let thread = thread::spawn(move || {
            loop {
                // read before the accept: a child that dialed before the stop
                // is queued by then, and the last accept still takes it
                let stop = after.load(Ordering::SeqCst);
                match listener.accept() {
                    Ok((conn, _)) => {
                        if !stop {
                            thread::sleep(hold);
                        }
                        drop(conn);
                        return true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && !stop => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return false,
                }
            }
        });
        Accepted { done, thread }
    }

    /// Whether the child connected; call it once the child has exited.
    fn connected(self) -> bool {
        self.done.store(true, Ordering::SeqCst);
        self.thread.join().expect("accept thread")
    }
}

/// The NAR metadata of a source that evaluation added to the store, whose
/// content-addressing method is the Nix Archive one.
fn nar_of_added(s: &SourceNode) -> &pb::NarMetadata {
    assert_eq!(
        s.content_address_method,
        EnumValue::Known(pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE),
        "{}",
        s.store_path.name
    );
    let nar = s.nar.as_option().expect("an added source carries its NAR");
    assert_eq!(
        nar.digest.algorithm,
        EnumValue::Known(pb::HashAlgorithm::HASH_ALGORITHM_SHA256)
    );
    assert_eq!(nar.digest.raw_bytes.len(), 32);
    nar
}

fn drv_name(node: &BuildNode) -> &str {
    node.drv_path
        .name
        .strip_suffix(".drv")
        .expect("BuildNode drv_path ends in .drv")
}

fn decode_proto_stream(bytes: &[u8]) -> Vec<EvalEvent> {
    let mut cursor = Cursor::new(bytes);
    let mut frames = Vec::new();
    while let Some(frame) = read_proto_frame(&mut cursor).expect("decode proto frame") {
        frames.push(frame);
    }
    frames
}

fn decode_json_stream(bytes: &[u8]) -> Vec<EvalEvent> {
    let text = str::from_utf8(bytes).expect("proto-json output is valid UTF-8");
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|line| serde_json::from_str::<EvalEvent>(line).expect("parse proto-json frame"))
        .collect()
}

/// Verifies strict monotonic sequence numbers, unique handles, bottom-up
/// topological ordering, and valid store-path round-tripping.
fn assert_valid_topological_stream(frames: &[EvalEvent]) {
    assert!(frames.len() >= 2, "stream must hold header and summary");
    assert!(
        matches!(frames[0].event, Some(eval_event::Event::Header(_))),
        "first frame must be StreamHeader"
    );
    assert!(
        matches!(
            frames.last().and_then(|f| f.event.as_ref()),
            Some(eval_event::Event::Summary(_))
        ),
        "last frame must be EvalSummary"
    );

    let mut seen_sources = HashSet::new();
    let mut seen_builds = HashSet::new();
    for (idx, frame) in frames.iter().enumerate() {
        assert_eq!(frame.seq, (idx + 1) as u64, "monotonic 1-based seq");
        match frame.event.as_ref().expect("frame event populated") {
            eval_event::Event::Header(h) => {
                assert!(!h.store_dir.is_empty());
                assert_eq!(h.eval_options_fingerprint.len(), 32);
            }
            // references are checked before the node's own handle goes in,
            // so a node that names itself is caught
            eval_event::Event::SourceNode(src) => {
                let sp = src.store_path.as_option().expect("source store_path");
                store_path_from_proto(sp).expect("valid source StorePath");
                if let Some(pb::source_node::Origin::InlineContent(inline)) = &src.origin {
                    for h in &inline.reference_handles {
                        assert!(
                            seen_sources.contains(h),
                            "inline source {} referenced handle {h} before emission",
                            src.handle
                        );
                    }
                }
                assert!(
                    seen_sources.insert(src.handle),
                    "duplicate source handle {}",
                    src.handle
                );
            }
            eval_event::Event::BuildNode(node) => {
                let sp = node.drv_path.as_option().expect("build drv_path");
                store_path_from_proto(sp).expect("valid build StorePath");
                for h in &node.input_source_handles {
                    assert!(
                        seen_sources.contains(h),
                        "build {} referenced source handle {h} before emission",
                        drv_name(node)
                    );
                }
                for dep in &node.input_builds {
                    assert!(
                        seen_builds.contains(&dep.node_handle),
                        "build {} referenced dep handle {} before emission",
                        drv_name(node),
                        dep.node_handle
                    );
                }
                assert!(
                    seen_builds.insert(node.handle),
                    "duplicate build handle {}",
                    node.handle
                );
            }
            eval_event::Event::PrunedNode(stub) => {
                assert!(
                    seen_builds.insert(stub.handle),
                    "duplicate pruned handle {}",
                    stub.handle
                );
                let sp = stub.drv_path.as_option().expect("pruned drv_path");
                store_path_from_proto(sp).expect("valid pruned StorePath");
            }
            eval_event::Event::TargetBinding(binding) => {
                assert!(
                    seen_builds.contains(&binding.root_handle),
                    "target {:?} referenced root handle {} before emission",
                    binding.attr_path,
                    binding.root_handle
                );
            }
            eval_event::Event::TargetError(_) | eval_event::Event::Summary(_) => {}
        }
    }
}

#[test]
fn proto_and_proto_json_topological_order_and_dedup() {
    let iets = bin();
    let expr = r#"
      let
        inner = builtins.toFile "inner.txt" "hello";
        outer = builtins.toFile "outer.txt" "ref=${inner}";
        shared = derivation {
          name = "shared";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "cat ${outer} > $out" ];
        };
        left = derivation {
          name = "left";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "echo ${shared} > $out" ];
        };
        right = derivation {
          name = "right";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "echo ${shared} > $out" ];
        };
      in {
        "a.b" = left;
        right = right;
      }
    "#;

    let proto_out = iets
        .cmd()
        .args(["eval-jobs", "--quiet", "--format", "proto", "-E", expr])
        .output()
        .expect("run iets eval-jobs --format proto");
    assert!(
        proto_out.status.success(),
        "proto failed: {}",
        String::from_utf8_lossy(&proto_out.stderr)
    );

    let json_out = iets
        .cmd()
        .args(["eval-jobs", "--quiet", "--format", "proto-json", "-E", expr])
        .output()
        .expect("run iets eval-jobs --format proto-json");
    assert!(
        json_out.status.success(),
        "proto-json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );

    let proto_frames = decode_proto_stream(&proto_out.stdout);
    let json_frames = decode_json_stream(&json_out.stdout);
    assert_valid_topological_stream(&proto_frames);
    assert_valid_topological_stream(&json_frames);
    assert_eq!(proto_frames.len(), json_frames.len());

    let mut build_names = Vec::new();
    let mut target_paths = Vec::new();
    let mut inline_sources = Vec::new();
    for frame in &proto_frames {
        match frame.event.as_ref().unwrap() {
            eval_event::Event::BuildNode(b) => {
                assert!(
                    b.hash_derivation_modulo.is_set(),
                    "regular drv '{}' should carry precomputed hashDerivationModulo",
                    drv_name(b)
                );
                assert_eq!(b.hash_derivation_modulo.raw_bytes.len(), 32);
                build_names.push(drv_name(b).to_string());
            }
            eval_event::Event::TargetBinding(t) => target_paths.push(t.attr_path.clone()),
            eval_event::Event::SourceNode(s) => {
                if let Some(pb::source_node::Origin::InlineContent(c)) = &s.origin {
                    // builtins.toFile adds a text store object
                    assert_eq!(
                        s.content_address_method,
                        EnumValue::Known(pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_TEXT)
                    );
                    inline_sources.push((s.handle, c.content.clone(), c.reference_handles.clone()));
                }
            }
            _ => {}
        }
    }

    // Diamond dependency `shared` emitted once before both `left` and `right`.
    assert_eq!(build_names, vec!["shared", "left", "right"]);
    // Attribute names with dots stay distinct elements in `attr_path`.
    assert_eq!(
        target_paths,
        vec![vec!["a.b".to_string()], vec!["right".to_string()]]
    );
    // Transitive `inner -> outer` toFile chain emitted bottom-up.
    assert_eq!(inline_sources.len(), 2);
    assert_eq!(inline_sources[0].1, b"hello");
    assert!(inline_sources[0].2.is_empty());
    assert_eq!(inline_sources[1].2, vec![inline_sources[0].0]);
}

#[test]
fn typed_lowering_promotes_options_handles_non_utf8_and_fod() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let non_utf8_path = dir.path().join("raw.bin");
    let raw_bytes = [0xff_u8, 0xfe, 0x80, b'o', b'k'];
    fs::write(&non_utf8_path, raw_bytes).expect("write binary fixture");

    let expr = format!(
        r#"let
          leaf = derivation {{
            name = "leaf";
            system = "x86_64-linux";
            builder = "/bin/sh";
          }};
          ca = derivation {{
            name = "floating-ca";
            system = "x86_64-linux";
            builder = "/bin/sh";
            __contentAddressed = true;
            outputHashMode = "recursive";
            outputHashAlgo = "sha256";
          }};
        in {{
          structured = derivation {{
            name = "structured-app";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "exit 0" ];
            __structuredAttrs = true;
            requiredSystemFeatures = [ "kvm" "big-parallel" ];
            preferLocalBuild = true;
            allowSubstitutes = false;
            passAsFile = [ "script" ];
            script = "echo hi";
            exportReferencesGraph.deps = [ leaf ];
            outputChecks.out = {{
              maxSize = 4096;
              allowedReferences = [];
              disallowedRequisites = [ "out" ];
            }};
            unsafeDiscardReferences.out = true;
            __noChroot = true;
          }};
          caConsumer = derivation {{
            name = "ca-consumer";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "echo ${{ca}} > $out" ];
          }};
          fod = derivation {{
            name = "fetched";
            system = "x86_64-linux";
            builder = "builtin:fetchurl";
            url = "https://example.invalid/file";
            executable = true;
            outputHashMode = "recursive";
            outputHashAlgo = "sha256";
            outputHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
          }};
          flatFod = derivation {{
            name = "flat-fetched";
            system = "x86_64-linux";
            builder = "/bin/sh";
            outputHashMode = "flat";
            outputHashAlgo = "sha256";
            outputHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
          }};
          channel = derivation {{
            name = "chan";
            system = "builtin";
            builder = "builtin:unpack-channel";
            channelName = "nixpkgs";
            src = leaf;
          }};
          profile = derivation {{
            name = "user-env";
            system = "builtin";
            builder = "builtin:buildenv";
            manifest = leaf;
            derivations = "true 5 1 ${{leaf}} false 10 1 /placeholder-raw";
          }};
          darwin = derivation {{
            name = "macos-app";
            system = "aarch64-darwin";
            builder = "/bin/sh";
            __sandboxProfile = "(allow default)";
            __darwinAllowLocalNetworking = true;
          }};
          binaryEnv = derivation {{
            name = "nonutf8-env";
            system = "x86_64-linux";
            builder = "/bin/sh";
            payload = builtins.readFile {path};
          }};
        }}"#,
        path = nix_path(&non_utf8_path)
    );

    let proto_out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--impure",
            "--format",
            "proto",
            "-E",
            &expr,
        ])
        .output()
        .expect("run proto");
    assert!(
        proto_out.status.success(),
        "proto failed: {}",
        String::from_utf8_lossy(&proto_out.stderr)
    );

    // Lossless Proto3 JSON succeeds on non-UTF-8 env values where plain JSON
    // serialization fails.
    let json_out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--impure",
            "--format",
            "proto-json",
            "-E",
            &expr,
        ])
        .output()
        .expect("run proto-json");
    assert!(
        json_out.status.success(),
        "proto-json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );

    let proto_frames = decode_proto_stream(&proto_out.stdout);
    let json_frames = decode_json_stream(&json_out.stdout);
    assert_valid_topological_stream(&proto_frames);
    assert_valid_topological_stream(&json_frames);

    let builds_by_name = |frames: &[EvalEvent]| -> HashMap<String, BuildNode> {
        frames
            .iter()
            .filter_map(|f| match f.event.as_ref() {
                Some(eval_event::Event::BuildNode(b)) => {
                    Some((drv_name(b).to_string(), (**b).clone()))
                }
                _ => None,
            })
            .collect()
    };

    for builds in [builds_by_name(&proto_frames), builds_by_name(&json_frames)] {
        let s = &builds["structured-app"];
        let c = s.constraints.as_option().expect("constraints");
        assert_eq!(c.required_system_features, vec!["big-parallel", "kvm"]);
        assert!(c.prefer_local_build);
        assert!(c.disallow_substitutes);
        assert_eq!(
            c.sandbox_mode,
            EnumValue::Known(pb::SandboxMode::SANDBOX_MODE_RELAXED)
        );
        assert!(
            !c.darwin.is_set(),
            "non-Darwin build must omit DarwinSandbox"
        );
        assert_eq!(s.pass_as_files, vec!["script"]);
        assert_eq!(s.reference_graph_exports.len(), 1);
        assert_eq!(s.reference_graph_exports[0].file_name, "deps");
        assert_eq!(s.reference_graph_exports[0].targets.len(), 1);
        assert!(matches!(
            s.reference_graph_exports[0].targets[0].target,
            Some(pb::reference_target::Target::StorePath(_))
        ));
        let cmd = s.command.as_option().expect("command");
        assert!(cmd.structured_attrs_json.is_some());
        assert!(
            !cmd.env.iter().any(|e| e.key == b"__json"),
            "promoted __json key must be moved to structured_attrs_json"
        );
        let check = s.outputs[0].check.as_option().expect("out OutputCheck");
        assert_eq!(check.max_size_bytes, Some(4096));
        let pol = check.reference_policy.as_option().expect("ReferencePolicy");
        assert!(pol.allowed_references.is_set());
        assert!(pol.allowed_references.entries.is_empty());
        assert_eq!(pol.disallowed_requisites.len(), 1);
        assert_eq!(
            pol.disallowed_requisites[0].target,
            Some(pb::reference_target::Target::OutputName("out".into()))
        );
        assert!(pol.unsafe_discard_references);

        let ca = &builds["floating-ca"];
        match &ca.outputs[0].mode {
            Some(pb::output_spec::Mode::FloatingCa(f)) => {
                assert_eq!(
                    f.content_address_method,
                    EnumValue::Known(pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE)
                );
                assert_eq!(
                    f.algorithm,
                    EnumValue::Known(pb::HashAlgorithm::HASH_ALGORITHM_SHA256)
                );
            }
            other => panic!("expected FloatingContentAddressedOutput, got {other:?}"),
        }
        assert!(
            ca.constraints
                .required_system_features
                .iter()
                .any(|f| f == "ca-derivations")
        );

        let ca_consumer = &builds["ca-consumer"];
        assert!(matches!(
            ca_consumer.outputs[0].mode,
            Some(pb::output_spec::Mode::Deferred(_))
        ));

        let fod = &builds["fetched"];
        let fod_c = fod.constraints.as_option().expect("fod constraints");
        assert_eq!(
            fod_c.sandbox_mode,
            EnumValue::Known(pb::SandboxMode::SANDBOX_MODE_NETWORK_ACCESS)
        );
        match &fod.command.builder.kind {
            Some(pb::builder::Kind::FetchUrl(fu)) => {
                assert_eq!(fu.url, "https://example.invalid/file");
                assert!(fu.executable);
                assert!(!fu.unpack);
            }
            other => panic!("expected typed FetchUrlBuilder, got {other:?}"),
        }
        for (name, method) in [
            (
                "fetched",
                pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE,
            ),
            (
                "flat-fetched",
                pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_FLAT,
            ),
        ] {
            match &builds[name].outputs[0].mode {
                Some(pb::output_spec::Mode::Fixed(f)) => {
                    assert_eq!(f.content_address_method, EnumValue::Known(method), "{name}");
                    assert_eq!(
                        f.digest.algorithm,
                        EnumValue::Known(pb::HashAlgorithm::HASH_ALGORITHM_SHA256)
                    );
                }
                other => panic!("expected FixedOutput for {name}, got {other:?}"),
            }
        }

        let chan = &builds["chan"];
        match &chan.command.builder.kind {
            Some(pb::builder::Kind::UnpackChannel(uc)) => {
                assert_eq!(uc.channel_name, "nixpkgs");
                assert!(matches!(
                    uc.src.target,
                    Some(pb::reference_target::Target::StorePath(_))
                ));
            }
            other => panic!("expected typed UnpackChannelBuilder, got {other:?}"),
        }

        let env_drv = &builds["user-env"];
        match &env_drv.command.builder.kind {
            Some(pb::builder::Kind::BuildEnv(be)) => {
                assert!(matches!(
                    be.manifest.target,
                    Some(pb::reference_target::Target::StorePath(_))
                ));
                assert_eq!(be.packages.len(), 2);
                assert!(be.packages[0].active);
                assert_eq!(be.packages[0].priority, 5);
                assert!(matches!(
                    be.packages[0].path.target,
                    Some(pb::reference_target::Target::StorePath(_))
                ));
                assert!(!be.packages[1].active);
                assert_eq!(be.packages[1].priority, 10);
                assert_eq!(
                    be.packages[1].path.target,
                    Some(pb::reference_target::Target::Raw("/placeholder-raw".into()))
                );
            }
            other => panic!("expected typed BuildEnvBuilder, got {other:?}"),
        }

        let darwin = &builds["macos-app"];
        let darwin_sb = darwin
            .constraints
            .darwin
            .as_option()
            .expect("DarwinSandbox");
        assert_eq!(darwin_sb.sandbox_profile, "(allow default)");
        assert!(darwin_sb.allow_local_networking);

        let bin_env = &builds["nonutf8-env"];
        let payload = bin_env
            .command
            .env
            .iter()
            .find(|e| e.key == b"payload")
            .expect("payload env var");
        assert_eq!(
            payload.value, raw_bytes,
            "non-UTF-8 env bytes must round-trip losslessly"
        );
    }
}

#[test]
fn flat_derivation_preserves_builder_env_and_user_output_checks() {
    let iets = bin();
    let expr = r#"{
      flat = derivation {
        name = "flat-env";
        system = "x86_64-linux";
        builder = "/bin/sh";
        outputChecks = "user-data";
        passAsFile = [ "script" ];
        script = "echo hi";
        allowSubstitutes = false;
        allowedReferences = [];
      };
    }"#;

    let out = iets
        .cmd()
        .args(["eval-jobs", "--quiet", "--format", "proto", "-E", expr])
        .output()
        .expect("run flat env test");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);

    let node = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::BuildNode(b)) => Some(b),
            _ => None,
        })
        .expect("flat BuildNode");

    // Typed scheduler metadata is populated...
    assert!(node.constraints.disallow_substitutes);
    assert_eq!(node.pass_as_files, vec!["script"]);
    let pol = node.outputs[0]
        .check
        .reference_policy
        .as_option()
        .expect("ReferencePolicy");
    assert!(pol.allowed_references.is_set());
    assert!(pol.allowed_references.entries.is_empty());

    // ...AND builder-visible flat env vars stay intact verbatim!
    let env_map: HashMap<&[u8], &[u8]> = node
        .command
        .env
        .iter()
        .map(|e| (e.key.as_slice(), e.value.as_slice()))
        .collect();
    assert_eq!(
        env_map.get(b"outputChecks".as_slice()),
        Some(&b"user-data".as_slice())
    );
    assert_eq!(
        env_map.get(b"passAsFile".as_slice()),
        Some(&b"script".as_slice())
    );
    assert_eq!(
        env_map.get(b"allowSubstitutes".as_slice()),
        Some(&b"".as_slice())
    );
}

#[test]
fn structured_attrs_permissive_options_and_deep_unrelated_nesting() {
    let iets = bin();
    let expr = r#"
      let
        nest = n: v: if n == 0 then v else { a = nest (n - 1) v; };
      in {
        deep = derivation {
          name = "permissive-structured";
          system = "x86_64-linux";
          builder = "/bin/sh";
          __structuredAttrs = true;
          requiredSystemFeatures = [ "kvm" "big-parallel" ];
          exportReferencesGraph = null;
          passAsFile = "not-a-list";
          outputChecks.out = {
            maxSize = 1024.0;
            ignoreSelfRefs = true;
          };
          unrelatedDeep = nest 150 "leaf";
        };
      }
    "#;

    let out = iets
        .cmd()
        .args(["eval-jobs", "--quiet", "--format", "proto", "-E", expr])
        .output()
        .expect("run permissive structuredAttrs");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);

    let node = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::BuildNode(b)) => Some(b),
            _ => None,
        })
        .expect("BuildNode");
    assert!(node.pass_as_files.is_empty());
    assert!(node.reference_graph_exports.is_empty());
    // requiredSystemFeatures must survive >128-level deep unrelated nesting.
    assert_eq!(
        node.constraints.required_system_features,
        vec!["big-parallel", "kvm"]
    );
    assert_eq!(node.outputs[0].check.max_size_bytes, Some(1024));
    assert!(node.outputs[0].check.reference_policy.ignore_self_refs);
}

#[test]
fn nul_bytes_in_command_are_rejected() {
    let ev = Evaluator::new();
    let state = LowerState::from_evaluator(&ev);
    let drv_path = StorePath::from_base_name("00000000000000000000000000000000-nul-test.drv")
        .expect("valid drv path");
    let out_path = StorePath::from_base_name("00000000000000000000000000000000-nul-test")
        .expect("valid out path");
    let mut drv = Derivation {
        name: "nul-test".into(),
        platform: "x86_64-linux".into(),
        builder: "/bin/sh".into(),
        args: vec![b"bad\0arg".to_vec()],
        ..Derivation::default()
    };
    drv.outputs
        .insert("out".into(), DerivationOutput::InputAddressed(out_path));

    let err = lower_build_node(&state, 1, &drv_path, drv, Vec::new(), Vec::new(), None)
        .expect_err("NUL byte in arg must be rejected");
    assert!(err.to_string().contains("NUL byte"), "{err}");
}

#[test]
fn unsafe_discard_output_dependency_emits_inline_drv_source() {
    let iets = bin();
    let expr = r#"
      let
        dep = derivation {
          name = "dep";
          system = "x86_64-linux";
          builder = "/bin/sh";
        };
      in derivation {
        name = "reads-drv";
        system = "x86_64-linux";
        builder = "/bin/sh";
        depDrv = builtins.unsafeDiscardOutputDependency dep.drvPath;
      }
    "#;

    let out = iets
        .cmd()
        .args(["eval-jobs", "--quiet", "--format", "proto", "-E", expr])
        .output()
        .expect("run proto");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);

    let inline_drv = frames.iter().find_map(|f| match f.event.as_ref() {
        Some(eval_event::Event::SourceNode(s)) if s.store_path.name.ends_with(".drv") => Some(s),
        _ => None,
    });
    let drv_src = inline_drv.expect("drv-as-inputSrc should emit as inline SourceNode");
    match &drv_src.origin {
        Some(pb::source_node::Origin::InlineContent(c)) => {
            assert!(
                c.content.starts_with(b"Derive("),
                "inline drv bytes should be preserved verbatim"
            );
        }
        other => panic!("expected InlineContent for drv-as-inputSrc, got {other:?}"),
    }
}

#[test]
fn filtered_local_empty_dir_and_spool_subpath_filters() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let sub = dir.path().join("pkg");
    let sibling = dir.path().join("other");
    fs::create_dir_all(&sub).expect("create pkg");
    fs::create_dir_all(&sibling).expect("create other");
    fs::write(sub.join("keep.txt"), "ok").expect("write keep");
    fs::write(sub.join("drop.tmp"), "no").expect("write drop");
    fs::write(sibling.join("unrelated.txt"), "sibling").expect("write sibling");

    // Create a tarball to exercise `Src::Spool` with a filtered subpath.
    let tar_path = dir.path().join("archive.tar");
    {
        let f = File::create(&tar_path).expect("create tar");
        let mut tar = TarBuilder::new(f);
        let mut h = tar::Header::new_gnu();
        h.set_size(2);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, "root/sub/keep.txt", &b"hi"[..])
            .expect("append keep");
        let mut h2 = tar::Header::new_gnu();
        h2.set_size(2);
        h2.set_mode(0o644);
        h2.set_cksum();
        tar.append_data(&mut h2, "root/sub/drop.tmp", &b"no"[..])
            .expect("append drop");
        tar.finish().expect("finish tar");
    }

    let expr = format!(
        r#"
        let
          srcKeep = builtins.filterSource (p: _: !(builtins.match ".*\\.tmp" p != null)) {sub};
          srcEmpty = builtins.filterSource (_: _: false) {sub};
          fetched = builtins.fetchTarball "file://{tar}";
          spoolSub = builtins.path {{
            path = fetched + "/sub";
            name = "spool-sub";
            filter = p: _: !(builtins.match ".*\\.tmp" p != null);
          }};
          spoolFile = builtins.path {{
            path = fetched + "/sub/keep.txt";
            name = "spool-file";
            filter = _: _: true;
          }};
        in {{
          keep = derivation {{
            name = "filtered-pkg";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "cp -r ${{srcKeep}} $out" ];
          }};
          empty = derivation {{
            name = "empty-dir";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "cp -r ${{srcEmpty}} $out" ];
          }};
          spool = derivation {{
            name = "spool-pkg";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "cp -r ${{spoolSub}} $out" ];
          }};
          spoolOne = derivation {{
            name = "spool-file-pkg";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "cat ${{spoolFile}} > $out" ];
          }};
        }}
        "#,
        sub = nix_path(&sub),
        tar = nix_string(&nix_native(&tar_path))
    );

    let out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--impure",
            "--format",
            "proto",
            "-E",
            &expr,
        ])
        .output()
        .expect("run filtered source test");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);

    let mut local_filters: Vec<(Vec<Vec<u8>>, u64)> = Vec::new();
    let mut spool_filter: Option<Vec<Vec<u8>>> = None;
    let mut saw_spool_file_unfiltered = false;
    for frame in &frames {
        if let Some(eval_event::Event::SourceNode(s)) = frame.event.as_ref() {
            match &s.origin {
                Some(pb::source_node::Origin::LocalPath(lp)) => {
                    let f = lp
                        .filter
                        .as_option()
                        .expect("directory filterSource must emit PathFilter");
                    local_filters.push((f.accepted_paths.clone(), nar_of_added(s).size_bytes));
                }
                Some(pb::source_node::Origin::InputStore(is)) => {
                    nar_of_added(s);
                    if is.subpath == b"sub" {
                        let f = is
                            .filter
                            .as_option()
                            .expect("filtered Spool dir subpath must emit PathFilter");
                        spool_filter = Some(f.accepted_paths.clone());
                    } else if is.subpath == b"sub/keep.txt" {
                        assert!(
                            is.filter.as_option().is_none(),
                            "regular file inside filtered Spool must omit PathFilter"
                        );
                        saw_spool_file_unfiltered = true;
                    }
                }
                _ => {}
            }
        }
    }
    local_filters.sort();
    // Both empty filtered directory (`[]`) and non-empty (`["keep.txt"]`) stay distinct!
    let (filters, nar_sizes): (Vec<_>, Vec<_>) = local_filters.into_iter().unzip();
    assert_eq!(
        filters,
        vec![Vec::<Vec<u8>>::new(), vec![b"keep.txt".to_vec()]]
    );
    // The NAR of an empty directory is 96 bytes; the kept file makes it longer.
    assert_eq!(nar_sizes[0], 96);
    assert!(nar_sizes[1] > 96, "{nar_sizes:?}");
    assert_eq!(spool_filter, Some(vec![b"keep.txt".to_vec()]));
    assert!(saw_spool_file_unfiltered);
}

#[test]
fn tls_configs_for_both_fetchurl_and_submit_do_not_panic() {
    // 1. Preparing an HTTPS endpoint reads no CA roots, so it holds in the Nix
    // sandbox, whose `NIX_SSL_CERT_FILE` names a file that is not there. The
    // TLS configuration (explicit aws-lc-rs provider) is built on connect,
    // which step 2 exercises.
    let prepared = prepare_submit_endpoint("https://127.0.0.1:443").expect("prepare https");
    assert_eq!(prepared.base_uri().scheme_str(), Some("https"));

    let iets = bin();

    // 2. Real binary `eval-jobs --submit https://...` against a TCP listener
    // fails cleanly at TLS handshake instead of panicking on dual providers.
    let submit_listener = TcpListener::bind("127.0.0.1:0").expect("bind submit tls listener");
    let submit_addr = submit_listener.local_addr().expect("submit local addr");
    let submit_accept = Accepted::spawn(submit_listener, Duration::ZERO);
    let submit_out = iets
        .cmd()
        .env("IETS_SUBMIT_TIMEOUT_MS", "2000")
        .args([
            "eval-jobs",
            "--submit",
            &format!("https://{submit_addr}"),
            "-E",
            r#"{ a = derivation { name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; }; }"#,
        ])
        .output()
        .expect("run https submit probe");
    let submit_stderr = String::from_utf8_lossy(&submit_out.stderr);
    assert!(
        submit_accept.connected(),
        "HTTPS --submit never dialed: {submit_stderr}"
    );
    assert!(!submit_out.status.success());
    assert!(
        !submit_stderr.contains("panicked") && !submit_stderr.contains("CryptoProvider"),
        "HTTPS --submit must not panic on dual rustls providers: {submit_stderr}"
    );

    // 3. Existing HTTPS `builtins.fetchurl` uses explicit ring provider without panicking.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy tls listener");
    let addr = listener.local_addr().expect("local addr");
    let accept = Accepted::spawn(listener, Duration::ZERO);

    let expr = format!(
        r#"builtins.fetchurl {{
          url = "https://{addr}/probe";
          sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        }}"#
    );
    let out = iets
        .cmd()
        .args(["eval", "--impure", "-E", &expr])
        .output()
        .expect("run https fetchurl probe");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(accept.connected(), "HTTPS fetchurl never dialed: {stderr}");
    assert!(!out.status.success());
    assert!(
        !stderr.contains("panicked") && !stderr.contains("CryptoProvider"),
        "HTTPS fetchurl must not panic on dual rustls providers: {stderr}"
    );
}

#[test]
fn proto_mode_rejects_incompatible_flags() {
    let iets = bin();
    let out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--format",
            "proto",
            "--submit",
            "http://127.0.0.1:9",
            "-E",
            "{}",
        ])
        .output()
        .expect("run incompatible flags");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--submit"), "{stderr}");

    let out2 = iets
        .cmd()
        .args([
            "eval-jobs",
            "--format",
            "proto",
            "--no-instantiate",
            "-E",
            "{}",
        ])
        .output()
        .expect("run --no-instantiate in graph mode");
    assert!(!out2.status.success());
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.contains("--no-instantiate"), "{stderr2}");

    // a worker streams to the server; stdout has one handle table
    let out3 = iets
        .cmd()
        .args(["eval-jobs", "--worker", "--format", "proto", "-E", "{}"])
        .output()
        .expect("run a proto worker without --submit");
    assert!(!out3.status.success());
    let stderr3 = String::from_utf8_lossy(&out3.stderr);
    assert!(
        stderr3.contains("--worker") && !stderr3.contains("panicked"),
        "{stderr3}"
    );
}

#[test]
fn fingerprint_changes_with_settings_and_arg_from_file() {
    // Library-level: system and pure-eval settings affect the fingerprint of
    // a session that read nix.conf, as a command line's does.
    let read = || {
        let session = Session::new();
        let _ = session.nix_conf.set(Config::empty());
        session
    };
    let mut a = EvalArgs::new();
    a.input = Some(Input::Expr("{}".into()));
    let fp_x86 = eval_options_fingerprint(
        &a,
        &EvalConfig::new().session(read()).system("x86_64-linux"),
        Opts::default(),
        None,
    );
    let fp_arm = eval_options_fingerprint(
        &a,
        &EvalConfig::new().session(read()).system("aarch64-linux"),
        Opts::default(),
        None,
    );
    assert_eq!(fp_x86.len(), 32);
    assert_ne!(fp_x86, fp_arm);

    // An explicit argument counts.
    let fp_arg = |v: &str| {
        let mut b = EvalArgs::new();
        b.input = Some(Input::Expr("{ x }: {}".into()));
        b.args = vec![("x".into(), ArgKind::Str(v.into()))];
        let cfg = EvalConfig::new().session(read()).system("x86_64-linux");
        eval_options_fingerprint(&b, &cfg, Opts::default(), None)
    };
    assert_ne!(fp_arg("one"), fp_arg("two"));

    // Which outputs an evaluation may read depends on both import from
    // derivation settings, which the cache key folds into one flag.
    let fp_ifd = |allow: &str, trace: &str| {
        let session = Session::new();
        let mut conf = Config::empty();
        conf.set("allow-import-from-derivation", allow);
        conf.set("trace-import-from-derivation", trace);
        let _ = session.nix_conf.set(conf);
        let cfg = EvalConfig::new().session(session).system("x86_64-linux");
        eval_options_fingerprint(&a, &cfg, Opts::default(), None)
    };
    assert_ne!(fp_ifd("true", "true"), fp_ifd("false", "false"));

    // A session that has not read nix.conf does not know what it will trust,
    // so it has no fingerprint to key a cache on, and it stays unread.
    let unread = EvalConfig::new()
        .session(Session::new())
        .system("x86_64-linux");
    assert!(eval_options_fingerprint(&a, &unread, Opts::default(), None).is_empty());
    assert!(unread.configured_session().nix_conf.get().is_none());

    // CLI-level: `--arg-from-file` contents, `--select`, and `--impure` vs
    // `--pure-eval` all change StreamHeader.eval_options_fingerprint.
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let f1 = dir.path().join("arg1.txt");
    let f2 = dir.path().join("arg2.txt");
    fs::write(&f1, "alpha").expect("write f1");
    fs::write(&f2, "beta").expect("write f2");

    let expr = r#"{ tag }: { a = derivation { name = tag; system = "x86_64-linux"; builder = "/bin/sh"; }; }"#;
    let run_fp = |extra: &[&str]| -> Vec<u8> {
        let mut args = vec!["eval-jobs", "--quiet", "--format", "proto"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["-E", expr]);
        let out = iets.cmd().args(&args).output().expect("run eval-jobs");
        assert!(
            out.status.success(),
            "failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let frames = decode_proto_stream(&out.stdout);
        match frames[0].event.as_ref().unwrap() {
            eval_event::Event::Header(h) => h.eval_options_fingerprint.clone(),
            other => panic!("expected header, got {other:?}"),
        }
    };

    let fp_a = run_fp(&["--arg-from-file", "tag", f1.to_str().unwrap()]);
    let fp_b = run_fp(&["--arg-from-file", "tag", f2.to_str().unwrap()]);
    let fp_impure = run_fp(&["--impure", "--arg-from-file", "tag", f1.to_str().unwrap()]);
    let fp_sel = run_fp(&[
        "--select",
        "x: x",
        "--arg-from-file",
        "tag",
        f1.to_str().unwrap(),
    ]);
    assert_ne!(fp_a, fp_b);
    assert_ne!(fp_a, fp_impure);
    assert_ne!(fp_a, fp_sel);

    // A file or stdin binding hashes as the `--argstr` it binds, which is
    // what a `--submit` collector passes its workers for stdin.
    assert_eq!(fp_a, run_fp(&["--argstr", "tag", "alpha"]));
    let mut child = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--format",
            "proto",
            "--arg-from-stdin",
            "tag",
            "-E",
            expr,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn eval-jobs");
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(b"alpha")
        .expect("write stdin");
    let out = child.wait_with_output().expect("run eval-jobs");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    match decode_proto_stream(&out.stdout)[0].event.as_ref().unwrap() {
        eval_event::Event::Header(h) => assert_eq!(h.eval_options_fingerprint, fp_a),
        other => panic!("expected header, got {other:?}"),
    }

    // Overwritten `--arg-from-file` is never opened when a later `--argstr`
    // wins, and raw non-UTF-8 bytes in `--arg-from-file` survive losslessly.
    let raw_file = dir.path().join("raw.bin");
    let raw_bytes = b"\xff\xfepayload";
    fs::write(&raw_file, raw_bytes).expect("write raw.bin");
    let raw_expr = r#"{ tag, raw }: { a = derivation { name = tag; system = "x86_64-linux"; builder = "/bin/sh"; inherit raw; }; }"#;
    let raw_out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--format",
            "proto",
            "--arg-from-file",
            "tag",
            "/nonexistent-shadowed-arg-file",
            "--argstr",
            "tag",
            "winner",
            "--arg-from-file",
            "raw",
            raw_file.to_str().unwrap(),
            "-E",
            raw_expr,
        ])
        .output()
        .expect("run shadowed and raw arg-from-file");
    assert!(
        raw_out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&raw_out.stderr)
    );
    let raw_frames = decode_proto_stream(&raw_out.stdout);
    let node = raw_frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::BuildNode(b)) => Some(b),
            _ => None,
        })
        .expect("BuildNode");
    assert_eq!(drv_name(node), "winner");
    let raw_env = node
        .command
        .env
        .iter()
        .find(|e| e.key == b"raw")
        .expect("raw env var");
    assert_eq!(raw_env.value, raw_bytes);
}

#[derive(Default)]
struct MockRbeState {
    cached_digests: HashSet<[u8; DIGEST_LEN]>,
    auto_cache: bool,
    sessions: u64,
    batch_frames: u64,
    max_batch_len: usize,
    last_seq: u64,
    auth_headers: Vec<Option<String>>,
    content_encodings: Vec<Option<String>>,
    offered_digests: Vec<[u8; DIGEST_LEN]>,
    received_sources: Vec<SourceNode>,
    received_builds: Vec<BuildNode>,
    received_pruned: Vec<PrunedNode>,
    received_targets: Vec<Vec<String>>,
    received_target_outputs: Vec<Vec<String>>,
    received_fatal_errors: Vec<String>,
    /// `(run_id, fingerprint)` of each stream's header.
    received_headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// `(run_id, run_part, tree_complete)` of each stream's summary.
    received_summaries: Vec<(Vec<u8>, bool, bool)>,
    fail_on_offer: Option<String>,
}

struct MockRbeService {
    state: Arc<Mutex<MockRbeState>>,
}

impl EvalSubmissionService for MockRbeService {
    #[allow(refining_impl_trait)]
    async fn submit(
        &self,
        ctx: RequestContext,
        mut requests: InboundStream<SubmitRequest>,
    ) -> ServiceResult<ServiceStream<SubmitResponse>> {
        let state = Arc::clone(&self.state);
        {
            let mut st = state.lock().unwrap();
            st.sessions += 1;
            st.auth_headers.push(
                ctx.headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string),
            );
            st.content_encodings.push(
                ctx.headers()
                    .get("connect-content-encoding")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string),
            );
        }
        let (tx, rx) = mpsc::channel::<Result<SubmitResponse, ConnectError>>(64);

        tokio::spawn(async move {
            let mut accepted_sources = 0u64;
            let mut accepted_builds = 0u64;
            let mut pruned = 0u64;
            let mut accepted_targets = 0u64;
            let mut stream_last_seq = 0u64;
            let mut run_id = Vec::new();

            let mut record_event = |st: &mut MockRbeState, frame: EvalEvent| {
                assert!(
                    frame.seq > stream_last_seq,
                    "EvalEvent seq must stay strictly monotonic across single and batched frames: {} <= {}",
                    frame.seq,
                    stream_last_seq
                );
                stream_last_seq = frame.seq;
                st.last_seq = frame.seq;
                match frame.event {
                    Some(eval_event::Event::Header(h)) => {
                        run_id = h.run_id.clone();
                        st.received_headers
                            .push((h.run_id, h.eval_options_fingerprint));
                    }
                    Some(eval_event::Event::SourceNode(s)) => {
                        accepted_sources += 1;
                        st.received_sources.push(*s);
                    }
                    Some(eval_event::Event::BuildNode(b)) => {
                        accepted_builds += 1;
                        if st.auto_cache
                            && let Ok(arr) =
                                <[u8; DIGEST_LEN]>::try_from(b.drv_path.digest.as_slice())
                        {
                            st.cached_digests.insert(arr);
                        }
                        st.received_builds.push(*b);
                    }
                    Some(eval_event::Event::PrunedNode(p)) => {
                        pruned += 1;
                        st.received_pruned.push(*p);
                    }
                    Some(eval_event::Event::TargetBinding(t)) => {
                        accepted_targets += 1;
                        st.received_targets.push(t.attr_path);
                        st.received_target_outputs.push(t.outputs);
                    }
                    Some(eval_event::Event::TargetError(e)) if e.fatal => {
                        st.received_fatal_errors.push(e.message);
                    }
                    Some(eval_event::Event::Summary(sm)) => {
                        st.received_summaries
                            .push((run_id.clone(), sm.run_part, sm.tree_complete));
                    }
                    _ => {}
                }
            };

            while let Some(item) = requests.next().await {
                let req = match item {
                    Ok(view) => match view.view().to_owned_message() {
                        Ok(m) => m,
                        Err(e) => {
                            let _ = tx
                                .send(Err(ConnectError::invalid_argument(e.to_string())))
                                .await;
                            return;
                        }
                    },
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        return;
                    }
                };
                match req.message {
                    Some(submit_request::Message::OfferNodes(offer)) => {
                        let fail = state.lock().unwrap().fail_on_offer.clone();
                        if let Some(msg) = fail {
                            let _ = tx.send(Err(ConnectError::permission_denied(msg))).await;
                            return;
                        }
                        let wave_id = offer.wave_id;
                        let missing = {
                            let mut st = state.lock().unwrap();
                            let mut missing = Vec::new();
                            for raw in offer.drv_digests {
                                let arr: [u8; DIGEST_LEN] =
                                    raw.as_slice().try_into().expect("20-byte digest");
                                st.offered_digests.push(arr);
                                if !st.cached_digests.contains(&arr) {
                                    missing.push(raw);
                                }
                            }
                            missing
                        };
                        let resp = SubmitResponse {
                            message: Some(submit_response::Message::RequestNodes(Box::new(
                                RequestNodes {
                                    missing_drv_digests: missing,
                                    wave_id,
                                    ..Default::default()
                                },
                            ))),
                            ..Default::default()
                        };
                        if tx.send(Ok(resp)).await.is_err() {
                            return;
                        }
                    }
                    Some(submit_request::Message::Event(frame)) => {
                        let mut st = state.lock().unwrap();
                        record_event(&mut st, *frame);
                    }
                    Some(submit_request::Message::EventBatch(batch)) => {
                        let mut st = state.lock().unwrap();
                        st.batch_frames += 1;
                        st.max_batch_len = st.max_batch_len.max(batch.events.len());
                        for frame in batch.events {
                            record_event(&mut st, frame);
                        }
                    }
                    None => {}
                }
            }

            let receipt = SubmitResponse {
                message: Some(submit_response::Message::Receipt(Box::new(
                    SubmissionReceipt {
                        accepted_source_nodes: accepted_sources,
                        accepted_build_nodes: accepted_builds,
                        pruned_nodes: pruned,
                        accepted_targets,
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            };
            let _ = tx.send(Ok(receipt)).await;
        });

        Response::stream_ok(ReceiverStream::new(rx))
    }
}

fn spawn_mock_rbe(
    rt: &tokio::runtime::Runtime,
) -> (String, Arc<Mutex<MockRbeState>>, oneshot::Sender<()>) {
    let rbe_state = Arc::new(Mutex::new(MockRbeState::default()));
    let svc = Arc::new(MockRbeService {
        state: Arc::clone(&rbe_state),
    });
    let router = svc.register(Router::new());

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let addr = rt.block_on(async {
        let bound = Server::bind("127.0.0.1:0").await.expect("bind mock RBE");
        let addr = bound.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = bound
                .serve_with_graceful_shutdown(router, async {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        addr
    });
    (format!("http://{addr}"), rbe_state, shutdown_tx)
}

#[cfg(unix)]
fn spawn_mock_rbe_unix(
    rt: &tokio::runtime::Runtime,
    sock_path: PathBuf,
) -> (String, Arc<Mutex<MockRbeState>>, oneshot::Sender<()>) {
    let rbe_state = Arc::new(Mutex::new(MockRbeState::default()));
    let svc = Arc::new(MockRbeService {
        state: Arc::clone(&rbe_state),
    });
    let router = svc.register(Router::new());
    let rpc_service = ConnectRpcService::new(router);
    let endpoint = format!("unix://{}", sock_path.display());

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    rt.block_on(async {
        let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind mock unix socket");
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break };
                        let svc = rpc_service.clone();
                        tokio::spawn(async move {
                            let io = hyper_util::rt::TokioIo::new(stream);
                            let builder = hyper_util::server::conn::auto::Builder::new(
                                hyper_util::rt::TokioExecutor::new(),
                            );
                            let _ = builder
                                .serve_connection(
                                    io,
                                    hyper_util::service::TowerToHyperService::new(svc),
                                )
                                .await;
                        });
                    }
                }
            }
        });
    });
    (endpoint, rbe_state, shutdown_tx)
}

#[test]
fn connectrpc_bidi_submit_prunes_cached_subgraphs_and_deep_chains() {
    let iets = bin();
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, rbe_state, shutdown_tx) = spawn_mock_rbe(&rt);

    // 6-level chain crosses TOP_DOWN_LEVELS = 4, exercising both frontier waves
    // and the chunked closure wave.
    let expr = r#"
      let
        src = builtins.toFile "base.txt" "leaf-content";
        d0 = derivation { name = "d0"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "cat ${src} > $out" ]; };
        d1 = derivation { name = "d1"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${d0} > $out" ]; };
        d2 = derivation { name = "d2"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${d1} > $out" ]; };
        d3 = derivation { name = "d3"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${d2} > $out" ]; };
        d4 = derivation { name = "d4"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${d3} > $out" ]; };
        d5 = derivation { name = "d5"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${d4} > $out" ]; };
      in { inherit d5; }
    "#;

    // Run 1: cold RBE cache receives the entire 6-node chain plus leaf source.
    let cold = iets
        .cmd()
        .args(["eval-jobs", "--submit", &endpoint, "-E", expr])
        .output()
        .expect("cold submit");
    assert!(
        cold.status.success(),
        "cold submit failed: {}",
        String::from_utf8_lossy(&cold.stderr)
    );

    let (d2_digest, d1_digest, d0_digest) = {
        let st = rbe_state.lock().unwrap();
        let names: Vec<&str> = st.received_builds.iter().map(drv_name).collect();
        assert_eq!(names, vec!["d0", "d1", "d2", "d3", "d4", "d5"]);
        assert_eq!(st.received_sources.len(), 1);
        assert!(st.received_pruned.is_empty());

        let find = |n: &str| -> [u8; 20] {
            st.received_builds
                .iter()
                .find(|b| drv_name(b) == n)
                .unwrap()
                .drv_path
                .digest
                .as_slice()
                .try_into()
                .unwrap()
        };
        (find("d2"), find("d1"), find("d0"))
    };

    // Run 2: warm RBE cache holds `d2` (at level 3, within TOP_DOWN_LEVELS = 4);
    // `d1`, `d0`, and `src` must never be offered or uploaded.
    {
        let mut st = rbe_state.lock().unwrap();
        st.offered_digests.clear();
        st.received_sources.clear();
        st.received_builds.clear();
        st.received_pruned.clear();
        st.received_targets.clear();
        st.cached_digests.insert(d2_digest);
    }

    let warm = iets
        .cmd()
        .args(["eval-jobs", "--submit", &endpoint, "-E", expr])
        .output()
        .expect("warm submit");
    assert!(
        warm.status.success(),
        "warm submit failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    {
        let st = rbe_state.lock().unwrap();
        let names: Vec<&str> = st.received_builds.iter().map(drv_name).collect();
        assert_eq!(names, vec!["d3", "d4", "d5"]);
        assert_eq!(st.received_pruned.len(), 1);
        assert_eq!(st.received_pruned[0].drv_path.digest, d2_digest);
        assert!(st.received_sources.is_empty());
        assert!(!st.offered_digests.contains(&d1_digest));
        assert!(!st.offered_digests.contains(&d0_digest));
    }

    // Run 3: multi-batch (>256 targets) sharing a cached leaf and uncached leaves.
    {
        let mut st = rbe_state.lock().unwrap();
        st.offered_digests.clear();
        st.received_sources.clear();
        st.received_builds.clear();
        st.received_pruned.clear();
        st.received_targets.clear();
        st.cached_digests.clear();
        st.cached_digests.insert(d1_digest);
        // what runs 1 and 2 batched does not count for run 3
        st.batch_frames = 0;
        st.max_batch_len = 0;
    }
    let multi_expr = r#"
      let
        src = builtins.toFile "base.txt" "leaf-content";
        d0 = derivation { name = "d0"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "cat ${src} > $out" ]; };
        d1 = derivation { name = "d1"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${d0} > $out" ]; };
        mk = i: {
          name = "t${toString i}";
          value = derivation {
            name = "job-${toString i}";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "echo ${d1} ${toString i} > $out" ];
          };
        };
      in builtins.listToAttrs (builtins.genList mk 270) // { cachedRoot = d1; }
    "#;
    let multi = iets
        .cmd()
        .args(["eval-jobs", "--submit", &endpoint, "-E", multi_expr])
        .output()
        .expect("multi-batch submit");
    assert!(
        multi.status.success(),
        "multi-batch failed: {}",
        String::from_utf8_lossy(&multi.stderr)
    );
    {
        let st = rbe_state.lock().unwrap();
        assert_eq!(st.received_targets.len(), 271);
        assert_eq!(st.received_builds.len(), 270);
        // `d1` is pruned once and shared by all 270 jobs + `cachedRoot` TargetBinding.
        assert_eq!(st.received_pruned.len(), 1);
        assert_eq!(st.received_pruned[0].drv_path.digest, d1_digest);
        assert!(
            st.batch_frames >= 2 && st.max_batch_len > 1,
            "multi-node submit should group EvalEvents into EventBatch frames: batch_frames={}, max_batch_len={}",
            st.batch_frames,
            st.max_batch_len
        );
    }

    let _ = shutdown_tx.send(());
}

#[test]
fn submit_surfaces_server_error_and_times_out_on_silent_server() {
    let iets = bin();
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, rbe_state, shutdown_tx) = spawn_mock_rbe(&rt);
    rbe_state.lock().unwrap().fail_on_offer = Some("quota exceeded".into());

    let expr =
        r#"{ a = derivation { name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; }; }"#;
    let err_out = iets
        .cmd()
        .args(["eval-jobs", "--submit", &endpoint, "-E", expr])
        .output()
        .expect("run failing submit");
    assert!(!err_out.status.success());
    let stderr = String::from_utf8_lossy(&err_out.stderr);
    assert!(
        stderr.contains("quota exceeded"),
        "expected server ConnectError message in stderr, got: {stderr}"
    );
    let _ = shutdown_tx.send(());

    // Silent TCP listener must hit the I/O timeout instead of hanging.
    let silent = TcpListener::bind("127.0.0.1:0").expect("bind silent listener");
    let addr = silent.local_addr().expect("local addr");
    let holder = Accepted::spawn(silent, Duration::from_secs(2));
    let timeout_out = iets
        .cmd()
        .env("IETS_SUBMIT_TIMEOUT_MS", "300")
        .args([
            "eval-jobs",
            "--submit",
            &format!("http://{addr}"),
            "-E",
            expr,
        ])
        .output()
        .expect("run timeout submit");
    let timeout_stderr = String::from_utf8_lossy(&timeout_out.stderr);
    assert!(
        holder.connected(),
        "--submit never dialed the silent server: {timeout_stderr}"
    );
    assert!(!timeout_out.status.success());
    assert!(
        timeout_stderr.contains("timed out"),
        "expected timeout error, got: {timeout_stderr}"
    );
}

#[test]
fn provenance_partial_and_fatal_errors() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let nix_file = dir.path().join("jobs.nix");
    fs::write(
        &nix_file,
        r#"{
  good = derivation {
    name = "good";
    system = "x86_64-linux";
    builder = "/bin/sh";
  };
  broken = throw "intentional failure";
}"#,
    )
    .expect("write jobs.nix");

    let out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--provenance",
            "--format",
            "proto",
            nix_file.to_str().unwrap(),
        ])
        .output()
        .expect("run provenance test");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);

    let mut saw_location = false;
    let mut saw_error = false;
    let mut summary = None;
    for frame in &frames {
        match frame.event.as_ref().unwrap() {
            eval_event::Event::BuildNode(b) if drv_name(b) == "good" => {
                let loc = b
                    .source_location
                    .as_option()
                    .expect("provenance SourceLocation");
                assert!(loc.file.ends_with("jobs.nix"), "{}", loc.file);
                assert!(loc.line >= 2);
                saw_location = true;
            }
            eval_event::Event::TargetError(e) => {
                assert_eq!(e.attr_path, vec!["broken"]);
                assert!(e.message.contains("intentional failure"), "{}", e.message);
                assert!(!e.fatal);
                saw_error = true;
            }
            eval_event::Event::Summary(s) => summary = Some((**s).clone()),
            _ => {}
        }
    }
    assert!(saw_location);
    assert!(saw_error);
    let s = summary.expect("EvalSummary");
    assert!(s.tree_complete);
    assert_eq!(s.target_count, 1);
    assert_eq!(s.error_count, 1);

    // Stack overflow is a fatal ErrorLine -> TargetError { fatal: true },
    // tree_complete = false, and non-zero exit code.
    let fatal_out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--format",
            "proto",
            "-E",
            "{ boom = let f = x: f x; in f 1; }",
        ])
        .output()
        .expect("run fatal stack overflow test");
    assert!(
        !fatal_out.status.success(),
        "fatal stack overflow must exit non-zero"
    );
    let fatal_frames = decode_proto_stream(&fatal_out.stdout);
    assert_valid_topological_stream(&fatal_frames);
    let fatal_err = fatal_frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::TargetError(e)) => Some(e),
            _ => None,
        })
        .expect("fatal TargetError");
    assert!(fatal_err.fatal, "StackOverflow must mark TargetError fatal");
    let fatal_summary = match fatal_frames.last().unwrap().event.as_ref().unwrap() {
        eval_event::Event::Summary(s) => s,
        other => panic!("expected summary, got {other:?}"),
    };
    assert!(!fatal_summary.tree_complete);
}

#[cfg(unix)]
#[test]
fn submit_over_unix_socket_with_bearer_token_and_zstd() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let sock = dir.path().join("rbe.sock");
    let token_file = dir.path().join("token");
    fs::write(&token_file, "  secret-bearer-token-42\n").expect("write token");

    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (base_endpoint, rbe_state, shutdown_tx) = spawn_mock_rbe_unix(&rt, sock);
    let endpoint = format!("{base_endpoint}?{}", token_file_query(&token_file));

    // Emit a derivation with >2 KiB of env text so zstd envelope compression
    // actually compresses the BuildNode frame above the 1 KiB threshold.
    let expr = r#"
      let
        pad = builtins.concatStringsSep "-" (builtins.genList (i: "segment-${toString i}-repeated-payload") 80);
      in {
        big = derivation {
          name = "big-zstd";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "echo ok > $out" ];
          BIG_PAD = pad;
        };
      }
    "#;

    let out = iets
        .cmd()
        .args(["eval-jobs", "--submit", &endpoint, "-E", expr])
        .output()
        .expect("run unix submit");
    assert!(
        out.status.success(),
        "unix submit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    {
        let st = rbe_state.lock().unwrap();
        assert_eq!(st.sessions, 1);
        assert_eq!(
            st.auth_headers,
            vec![Some("Bearer secret-bearer-token-42".to_string())]
        );
        assert_eq!(st.content_encodings, vec![Some("zstd".to_string())]);
        assert_eq!(st.received_targets, vec![vec!["big".to_string()]]);
        assert_eq!(st.received_builds.len(), 1);
        assert_eq!(drv_name(&st.received_builds[0]), "big-zstd");
    }

    let _ = shutdown_tx.send(());
}

#[test]
fn submit_auth_netrc_userinfo_and_validation() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let token_file = dir.path().join("tok");
    fs::write(&token_file, "oidc-token-123\n").expect("write tok");

    // 1. `token-file` over cleartext http:// is refused.
    assert!(
        prepare_submit_endpoint(&format!(
            "http://127.0.0.1:8080?{}",
            token_file_query(&token_file)
        ))
        .is_err()
    );
    // 2. Conflicting URL userinfo + token-file is refused.
    assert!(
        prepare_submit_endpoint(&format!(
            "https://alice:pw@example.com?{}",
            token_file_query(&token_file)
        ))
        .is_err()
    );
    // 3. Unknown query param is refused.
    assert!(prepare_submit_endpoint("https://example.com?bogus=1").is_err());
    // A URL that does not parse keeps its password out of the message.
    for bad in [
        "https://alice:s3cret@rbe.example.com:port/v1",
        "https://alice:s3/cret@rbe.example.com:port/v1",
        "https://alice:s3?cret@rbe.example.com:port/v1",
        "https://alice:s3#cret@rbe.example.com:port/v1",
    ] {
        let msg = match prepare_submit_endpoint(bad) {
            Ok(_) => panic!("{bad} parsed"),
            Err(e) => e.to_string(),
        };
        assert!(!msg.contains("s3"), "{msg}");
        assert!(msg.contains("rbe.example.com"), "{msg}");
    }
    // 4. `token-file` over https:// resolves Bearer header and strips query from base_uri.
    let https_tok = prepare_submit_endpoint(&format!(
        "https://rbe.example.com/v1?{}",
        token_file_query(&token_file)
    ))
    .expect("https token-file");
    assert_eq!(https_tok.authorization(), Some("Bearer oidc-token-123"));
    assert_eq!(
        https_tok.base_uri().to_string(),
        "https://rbe.example.com/v1"
    );

    // 5. `netrc-file` applies to https:// only and never leaks to http://.
    let netrc = dir.path().join("netrc");
    fs::write(
        &netrc,
        "machine rbe.example.com login alice password s3cret\n",
    )
    .expect("write netrc");
    let sess = iets::session::Session::with_env(
        iets::env::Env::isolated()
            .with([("NIX_CONFIG", format!("netrc-file = {}", netrc.display()))]),
    );
    {
        let _entered = sess.enter();
        let https_netrc = prepare_submit_endpoint("https://rbe.example.com").expect("https netrc");
        assert_eq!(https_netrc.authorization(), Some("Basic YWxpY2U6czNjcmV0"));
        let http_no_netrc =
            prepare_submit_endpoint("http://rbe.example.com").expect("http no netrc");
        assert_eq!(http_no_netrc.authorization(), None);
    }

    // 6. Real end-to-end HTTP userinfo Basic auth reaches mock RBE server and
    // strips credentials from the request URI.
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, rbe_state, shutdown_tx) = spawn_mock_rbe(&rt);
    let authed_endpoint = endpoint.replacen("http://", "http://alice:s3cret@", 1);
    let out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--submit",
            &authed_endpoint,
            "-E",
            r#"{ a = derivation { name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; }; }"#,
        ])
        .output()
        .expect("run authed submit");
    assert!(
        out.status.success(),
        "authed submit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    {
        let st = rbe_state.lock().unwrap();
        assert_eq!(
            st.auth_headers,
            vec![Some("Basic YWxpY2U6czNjcmV0".to_string())]
        );
        assert_eq!(st.content_encodings, vec![Some("zstd".to_string())]);
    }
    let _ = shutdown_tx.send(());
}

#[test]
fn submit_with_max_memory_size_restarts_workers_and_proto_rejects_it() {
    let iets = bin();

    // 1. Explicit `--max-memory-size > 0` with stdout `--format proto` fails fast.
    let bad = iets
        .cmd()
        .args([
            "eval-jobs",
            "--format",
            "proto",
            "--max-memory-size",
            "128",
            "-E",
            r#"{ a = derivation { name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; }; }"#,
        ])
        .output()
        .expect("run bad max-memory-size");
    assert!(!bad.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("--max-memory-size"),
        "expected clear --max-memory-size usage error, got: {bad_stderr}"
    );

    // 2. Where the peak RSS cannot be read, a worker would never restart,
    // so an explicit limit with `--submit` is refused.
    if iets::jobs::collector::peak_rss_mb() == 0 {
        let out = iets
            .cmd()
            .args([
                "eval-jobs",
                "--submit",
                "http://127.0.0.1:9",
                "--max-memory-size",
                "1",
                "-E",
                "{}",
            ])
            .output()
            .expect("run submit with an unsampled limit");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("peak RSS"), "{stderr}");
        return;
    }

    // 3. Explicit `--max-memory-size 1` with `--submit` runs collector workers,
    // restarts workers as RSS crosses 1 MB, submits all targets, and prunes
    // shared base derivations across workers.
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, rbe_state, shutdown_tx) = spawn_mock_rbe(&rt);
    rbe_state.lock().unwrap().auto_cache = true;

    let expr = r#"
      let
        base = derivation { name = "shared-base"; system = "x86_64-linux"; builder = "/bin/sh"; };
        mk = i: derivation {
          name = "pkg-${toString i}";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "echo ${base} ${toString i} > $out" ];
        };
      in builtins.listToAttrs (builtins.genList (i: { name = "p${toString i}"; value = mk i; }) 6)
    "#;

    // one collector slot: a second worker is one that replaced the first
    let out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--submit",
            &endpoint,
            "--workers",
            "1",
            "--max-memory-size",
            "1",
            "-E",
            expr,
        ])
        .output()
        .expect("run submit with max-memory-size");
    assert!(
        out.status.success(),
        "submit with --max-memory-size failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    {
        let st = rbe_state.lock().unwrap();
        let (parts, ends): (Vec<_>, Vec<_>) =
            st.received_summaries.iter().partition(|(_, part, _)| *part);
        assert!(
            parts.len() >= 2,
            "one collector slot needs replacement workers under --max-memory-size 1: {:?}",
            st.received_summaries
        );
        // each worker's stream is a share of one run, never the whole tree;
        // the run's own end says the run is complete
        let [(run_id, _, complete)] = ends.as_slice() else {
            panic!("one end of the run: {:?}", st.received_summaries);
        };
        assert!(*complete, "{:?}", st.received_summaries);
        assert_eq!(run_id.len(), 16);
        assert!(
            parts
                .iter()
                .all(|(id, _, complete)| id == run_id && !complete),
            "{:?}",
            st.received_summaries
        );
        // every stream of the run has the fingerprint one process would
        let fingerprints: HashSet<_> = st.received_headers.iter().map(|(_, fp)| fp).collect();
        assert_eq!(fingerprints.len(), 1, "{:?}", st.received_headers);
        assert!(fingerprints.iter().all(|fp| fp.len() == 32));
        let mut targets: Vec<String> = st.received_targets.iter().map(|p| p.join(".")).collect();
        targets.sort();
        assert_eq!(targets, vec!["p0", "p1", "p2", "p3", "p4", "p5"]);
        assert!(
            !st.received_pruned.is_empty(),
            "expected shared-base to be pruned by subsequent worker sessions"
        );
    }

    let _ = shutdown_tx.send(());
}

#[test]
fn proto_keeps_drv_without_aterm_and_evicts_after_emission() {
    // as the CLIs run it: what each derivation was made of stays, so a later
    // read of a `.drv` renders its text again
    let mut ev = EvalConfig::new()
        .keep_aterm(false)
        .keep_drv(true)
        .keep_drv_source(true)
        .keep_site(false)
        .build();
    let (root_path, build_count) = emit_evict_pair(&mut ev);
    assert_eq!(build_count, 2);

    // After emission: retained `drv` payloads are evicted while lightweight
    // metadata (`outputs`, `references`) and `hash_cache` stay live.
    for (path, info) in ev.drv.drvs.lock().iter() {
        assert!(info.drv.is_none(), "evicted {path} must drop DrvInfo.drv");
        assert!(
            info.aterm.is_none(),
            "evicted {path} must not have DrvInfo.aterm"
        );
        assert!(info.source.is_some(), "{path} keeps what renders it again");
        assert!(!info.outputs.is_empty(), "outputs metadata stays intact");
    }
    assert!(ev.drv.hash_cache.lock().unwrap().contains_key(&root_path));

    // Without a way to render it again, the payload is the only text there
    // is, so it stays.
    let mut ev = EvalConfig::new()
        .keep_aterm(false)
        .keep_drv(true)
        .keep_site(false)
        .build();
    let (_, build_count) = emit_evict_pair(&mut ev);
    assert_eq!(build_count, 2);
    for (path, info) in ev.drv.drvs.lock().iter() {
        assert!(info.drv.is_some(), "{path} cannot be rendered again");
    }
}

/// Evaluates `b`, which depends on `a`, and streams it: the root drv path and
/// the number of `BuildNode`s.
fn emit_evict_pair(ev: &mut Evaluator) -> (StorePath, usize) {
    let val = ev
        .eval_string(
            r#"let
              a = derivation { name = "evict-a"; system = "x86_64-linux"; builder = "/bin/sh"; };
              b = derivation { name = "evict-b"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${a} > $out" ]; };
            in b.drvPath"#,
            b"/tmp",
        )
        .expect("eval drv");
    let drv_path_str = ev
        .force_string(val, iets::eval::Pos::NONE, "evict test")
        .expect("drvPath string")
        .bytes;
    let root_path =
        StorePath::parse(str::from_utf8(drv_path_str).unwrap()).expect("root StorePath");

    // Before emission: every evaluated derivation has `drv: Some` and `aterm: None`.
    assert_eq!(ev.drv.drvs.len(), 2);
    for info in ev.drv.drvs.lock().values() {
        assert!(
            info.aterm.is_none(),
            "graph mode must not retain ATerm bytes"
        );
        assert!(info.drv.is_some(), "keep_drv must retain typed Derivation");
    }

    let state = LowerState::from_evaluator(ev);
    let mut emitter = iets::proto::stream::EvalEmitter::new();
    let mut stepper = emitter.start_target(iets::proto::stream::EvalTarget {
        attr_path: vec!["b".into()],
        drv_path: root_path.clone(),
        meta_json: None,
        outputs: Vec::new(),
    });
    let mut build_count = 0usize;
    while let Some(frame) = stepper
        .next_frame(&mut emitter, &state, false, None, None)
        .expect("step frame")
    {
        if matches!(frame.event, Some(eval_event::Event::BuildNode(_))) {
            build_count += 1;
        }
    }
    (root_path, build_count)
}

#[test]
fn plumbing_resolve_streams_proto_and_proto_json_with_outputs() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let src_file = dir.path().join("hello.txt");
    fs::write(&src_file, "hello from resolve\n").expect("write source");
    let expr = dir.path().join("pkg.nix");
    fs::write(
        &expr,
        r#"
let
  mk = args: derivation ({ system = "x86_64-linux"; builder = "/bin/sh"; } // args);
  src = builtins.path { path = ./hello.txt; name = "hello-src"; };
  dep = mk {
    name = "resolve-dep";
    args = [ "-c" "cp ${src} $out" ];
  };
  pkg = mk {
    name = "resolve-pkg";
    outputs = [ "out" "dev" "doc" ];
    args = [ "-c" "echo ${dep} > $out; touch $dev $doc" ];
  } // {
    meta = { outputsToInstall = [ "out" "dev" ]; };
  };
in {
  nested = {
    inherit pkg;
    # the same derivation at another path, for another output
    pkgDev = pkg.dev;
    recurseForDerivations = true;
  };
}
"#,
    )
    .expect("write pkg.nix");

    // 1. `--walk to-install --format proto` emits source + dep + pkg bottom-up
    // and records `outputs = ["out", "dev"]` on TargetBinding.
    let proto_out = iets
        .cmd()
        .args([
            "plumbing",
            "resolve",
            "--walk",
            "to-install",
            "--format",
            "proto",
            "-A",
            "nested.pkg",
            expr.to_str().unwrap(),
        ])
        .output()
        .expect("run plumbing resolve proto");
    assert!(
        proto_out.status.success(),
        "plumbing resolve proto failed: {}",
        String::from_utf8_lossy(&proto_out.stderr)
    );
    let frames = decode_proto_stream(&proto_out.stdout);
    let mut seen_handles = HashSet::new();
    let mut source_count = 0usize;
    let mut build_names = Vec::new();
    let mut targets = Vec::new();
    let mut summary = None;

    for frame in &frames {
        match frame.event.as_ref().expect("event") {
            eval_event::Event::Header(h) => {
                assert_eq!(h.eval_options_fingerprint.len(), 32);
            }
            eval_event::Event::SourceNode(s) => {
                source_count += 1;
                seen_handles.insert(s.handle);
            }
            eval_event::Event::BuildNode(b) => {
                for &sh in &b.input_source_handles {
                    assert!(seen_handles.contains(&sh), "source must precede build");
                }
                for dep in &b.input_builds {
                    assert!(
                        seen_handles.contains(&dep.node_handle),
                        "dep must precede build"
                    );
                }
                seen_handles.insert(b.handle);
                build_names.push(drv_name(b).to_string());
            }
            eval_event::Event::TargetBinding(tb) => {
                assert!(seen_handles.contains(&tb.root_handle));
                targets.push((tb.attr_path.clone(), tb.outputs.clone()));
            }
            eval_event::Event::Summary(s) => summary = Some(s.clone()),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(source_count, 1);
    assert_eq!(build_names, vec!["resolve-dep", "resolve-pkg"]);
    assert_eq!(
        targets,
        vec![(
            vec!["nested".to_string(), "pkg".to_string()],
            vec!["dev".to_string(), "out".to_string()],
        )]
    );
    let summary = summary.expect("EvalSummary");
    assert!(summary.tree_complete);
    assert_eq!(summary.source_node_count, 1);
    assert_eq!(summary.build_node_count, 2);
    assert_eq!(summary.target_count, 1);
    // the binding's root is resolve-pkg itself, not a node it depends on
    let bound = resolved(&frames);
    assert_eq!(
        bound.0,
        [(
            vec!["nested".to_string(), "pkg".to_string()],
            vec!["dev".to_string(), "out".to_string()],
            "resolve-pkg".to_string(),
        )]
    );

    // 2. `--format proto-json` produces matching NDJSON frames.
    let json_out = iets
        .cmd()
        .args([
            "plumbing",
            "resolve",
            "--walk",
            "to-install",
            "--format",
            "proto-json",
            "-A",
            "nested.pkg",
            expr.to_str().unwrap(),
        ])
        .output()
        .expect("run plumbing resolve proto-json");
    assert!(
        json_out.status.success(),
        "plumbing resolve proto-json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json_frames = decode_json_stream(&json_out.stdout);
    assert_eq!(json_frames.len(), frames.len());
    // the same bindings, outputs and summary, not only as many frames
    assert_eq!(resolved(&json_frames), bound);

    // 3. `--walk get-drvs` traverses `recurseForDerivations = true` and emits
    // the discovered attribute path + output.
    let get_drvs_out = iets
        .cmd()
        .args([
            "plumbing",
            "resolve",
            "--walk",
            "get-drvs",
            "--format",
            "proto",
            "-A",
            "nested",
            expr.to_str().unwrap(),
        ])
        .output()
        .expect("run plumbing resolve get-drvs");
    assert!(
        get_drvs_out.status.success(),
        "plumbing resolve get-drvs failed: {}",
        String::from_utf8_lossy(&get_drvs_out.stderr)
    );
    let get_drvs_targets: Vec<_> = decode_proto_stream(&get_drvs_out.stdout)
        .into_iter()
        .filter_map(|f| match f.event {
            Some(eval_event::Event::TargetBinding(tb)) => Some((tb.attr_path, tb.outputs)),
            _ => None,
        })
        .collect();
    // each output is bound at the path the walk reached it by
    assert_eq!(
        get_drvs_targets,
        vec![
            (
                vec!["nested".to_string(), "pkg".to_string()],
                vec!["out".to_string()],
            ),
            (
                vec!["nested".to_string(), "pkgDev".to_string()],
                vec!["dev".to_string()],
            ),
        ]
    );

    // 4. Reject incompatible flag combinations cleanly (usage error exit 2).
    for bad_args in [
        vec![
            "plumbing",
            "resolve",
            "--no-drvs",
            "--format",
            "proto",
            "-E",
            "1",
        ],
        vec![
            "plumbing",
            "resolve",
            "--dump-drvs",
            dir.path().to_str().unwrap(),
            "--format",
            "proto",
            "-E",
            "1",
        ],
        vec![
            "plumbing",
            "resolve",
            "--format",
            "proto",
            "--submit",
            "http://127.0.0.1:9",
            "-E",
            "1",
        ],
    ] {
        let out = iets
            .cmd()
            .args(&bad_args)
            .output()
            .expect("run bad resolve");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage error for {bad_args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn plumbing_resolve_submits_to_connectrpc_with_pruning() {
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, state, shutdown_tx) = spawn_mock_rbe(&rt);
    state.lock().unwrap().auto_cache = true;
    let iets = bin();
    let dir = tempdir().expect("tempdir");

    let mk_expr = |tag: &str| {
        format!(
            r#"
let
  mk = args: derivation ({{ system = "x86_64-linux"; builder = "/bin/sh"; }} // args);
  base = mk {{ name = "resolve-shared-base"; args = [ "-c" "echo base > $out" ]; }};
  leaf = mk {{
    name = "resolve-leaf-{tag}";
    outputs = [ "out" "dev" ];
    args = [ "-c" "echo ${{base}}-{tag} > $out; touch $dev" ];
  }} // {{ meta = {{ outputsToInstall = [ "out" "dev" ]; }}; }};
in leaf
"#
        )
    };

    let f1 = dir.path().join("r1.nix");
    fs::write(&f1, mk_expr("v1")).expect("write r1.nix");
    let out1 = iets
        .cmd()
        .args([
            "plumbing",
            "resolve",
            "--walk",
            "to-install",
            "--submit",
            &endpoint,
            f1.to_str().unwrap(),
        ])
        .output()
        .expect("run resolve submit 1");
    assert!(
        out1.status.success(),
        "resolve submit 1 failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(st.sessions, 1);
        assert_eq!(st.received_builds.len(), 2);
        assert_eq!(st.received_pruned.len(), 0);
        assert_eq!(
            st.received_target_outputs,
            vec![vec!["dev".to_string(), "out".to_string()]]
        );
    }

    // Second submission changes only the leaf: the shared base is pruned.
    let f2 = dir.path().join("r2.nix");
    fs::write(&f2, mk_expr("v2")).expect("write r2.nix");
    let out2 = iets
        .cmd()
        .args([
            "plumbing",
            "resolve",
            "--walk",
            "to-install",
            "--submit",
            &endpoint,
            f2.to_str().unwrap(),
        ])
        .output()
        .expect("run resolve submit 2");
    assert!(
        out2.status.success(),
        "resolve submit 2 failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(st.sessions, 2);
        assert_eq!(st.received_builds.len(), 3);
        assert_eq!(st.received_pruned.len(), 1);
        assert_eq!(st.received_target_outputs.len(), 2);
        assert_eq!(
            st.received_target_outputs[1],
            vec!["dev".to_string(), "out".to_string()]
        );
    }

    let _ = shutdown_tx.send(());
}

/// End-to-end proof that `iets.eval.v1.EvalEvent` carries everything needed to
/// execute a multi-stage Nix build DAG without ATerm, `.drv` files, or a Nix
/// daemon: evaluates via `iets plumbing resolve --format proto` under an
/// isolated `NIX_STORE_DIR`, materializes `SourceNode`s (`LocalPath` and
/// `InlineContent`), executes each `BuildNode` (`passAsFile` and
/// `__structuredAttrs`), and verifies the resulting store outputs on disk.
#[cfg(unix)]
#[test]
fn proto_executes_build_dag_without_aterm() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let store_root = dir.path().join("store");
    let src_file = dir.path().join("input.txt");
    fs::write(&src_file, "local-src-ok\n").expect("write input.txt");

    let expr = dir.path().join("build.nix");
    fs::write(
        &expr,
        r#"
let
  localSrc = builtins.path { path = ./input.txt; name = "local-src"; };
  inlineSrc = builtins.toFile "inline-note" "inline-note-ok\n";
  dep = derivation {
    name = "proto-dep";
    system = "x86_64-linux";
    builder = "/bin/sh";
    passAsFile = [ "greeting" ];
    greeting = "pass-as-file-ok";
    args = [
      "-c"
      ''
        IFS= read -r a < "${localSrc}"
        IFS= read -r b < "${inlineSrc}"
        IFS= read -r c < "$greetingPath"
        printf 'dep:%s|%s|%s\n' "$a" "$b" "$c" > "$out"
      ''
    ];
  };
  app = derivation {
    name = "proto-app";
    system = "x86_64-linux";
    builder = "/bin/sh";
    __structuredAttrs = true;
    outputs = [ "out" "dev" ];
    tag = "structured-ok";
    args = [
      "-c"
      ''
        . "$NIX_ATTRS_SH_FILE"
        IFS= read -r dep_line < "${dep}"
        IFS= read -r json_line < "$NIX_ATTRS_JSON_FILE"
        printf 'app:%s|%s\n' "$dep_line" "$json_line" > "$out"
        printf 'dev:%s\n' "$dep_line" > "$dev"
      ''
    ];
  } // {
    meta = { outputsToInstall = [ "out" "dev" ]; };
  };
in app
"#,
    )
    .expect("write build.nix");

    let out = iets
        .cmd()
        .env("NIX_STORE_DIR", &store_root)
        .args([
            "plumbing",
            "resolve",
            "--walk",
            "to-install",
            "--format",
            "proto",
            expr.to_str().unwrap(),
        ])
        .output()
        .expect("run plumbing resolve proto");
    assert!(
        out.status.success(),
        "plumbing resolve proto failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let events = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&events);

    let mut store_dir = String::new();
    let mut realised_sources: HashSet<u32> = HashSet::new();
    let mut realised_builds: HashMap<u32, HashMap<String, PathBuf>> = HashMap::new();
    let mut resolved_targets: Vec<(u32, Vec<String>)> = Vec::new();

    for ev in &events {
        match ev.event.as_ref().expect("event") {
            eval_event::Event::Header(h) => {
                store_dir = h.store_dir.clone();
                assert_eq!(PathBuf::from(&store_dir), store_root);
                fs::create_dir_all(&store_dir).expect("create virtual store dir");
            }
            eval_event::Event::SourceNode(src) => {
                let sp = store_path_from_proto(src.store_path.as_option().expect("source path"))
                    .expect("valid StorePath");
                let dst = PathBuf::from(&store_dir).join(sp.base_name());
                match src.origin.as_ref().expect("source origin") {
                    pb::source_node::Origin::LocalPath(lp) => {
                        let origin = PathBuf::from(OsStr::from_bytes(&lp.path));
                        fs::copy(&origin, &dst).expect("stage LocalPath source");
                    }
                    pb::source_node::Origin::InlineContent(ic) => {
                        fs::write(&dst, &ic.content).expect("stage InlineContent source");
                    }
                    other => panic!("unexpected source origin in test: {other:?}"),
                }
                realised_sources.insert(src.handle);
            }
            eval_event::Event::BuildNode(build) => {
                for sh in &build.input_source_handles {
                    assert!(
                        realised_sources.contains(sh),
                        "source handle {sh} must be materialized before build"
                    );
                }
                for dep in &build.input_builds {
                    assert!(
                        realised_builds.contains_key(&dep.node_handle),
                        "input build handle {} must be built before dependent",
                        dep.node_handle
                    );
                }

                let work = tempdir().expect("build work dir");
                let cmd_pb = build.command.as_option().expect("BuildNode.command");
                let builder = match cmd_pb.builder.as_option().and_then(|b| b.kind.as_ref()) {
                    Some(pb::builder::Kind::Executable(bytes)) => OsStr::from_bytes(bytes),
                    other => panic!("unexpected builder kind: {other:?}"),
                };

                let mut env_map: HashMap<Vec<u8>, Vec<u8>> = cmd_pb
                    .env
                    .iter()
                    .map(|e| (e.key.clone(), e.value.clone()))
                    .collect();

                for var_name in &build.pass_as_files {
                    let val = env_map
                        .remove(var_name.as_bytes())
                        .expect("passAsFile var present in Command.env");
                    let path = work.path().join(format!(".attr-{var_name}"));
                    fs::write(&path, &val).expect("write passAsFile");
                    env_map.insert(
                        format!("{var_name}Path").into_bytes(),
                        path.as_os_str().as_bytes().to_vec(),
                    );
                }

                let mut out_paths: HashMap<String, PathBuf> = HashMap::new();
                for spec in &build.outputs {
                    let sp = match spec.mode.as_ref() {
                        Some(pb::output_spec::Mode::InputAddressed(ia)) => store_path_from_proto(
                            ia.store_path.as_option().expect("input_addressed path"),
                        )
                        .expect("valid output StorePath"),
                        other => panic!("unexpected output mode in test: {other:?}"),
                    };
                    out_paths.insert(
                        spec.name.clone(),
                        PathBuf::from(&store_dir).join(sp.base_name()),
                    );
                }

                if let Some(json_bytes) = &cmd_pb.structured_attrs_json {
                    let json_path = work.path().join(".attrs.json");
                    fs::write(&json_path, json_bytes).expect("write .attrs.json");
                    env_map.insert(
                        b"NIX_ATTRS_JSON_FILE".to_vec(),
                        json_path.as_os_str().as_bytes().to_vec(),
                    );
                    let mut sh_buf = String::new();
                    for (name, path) in &out_paths {
                        // single-quoted, with each `'` closed, escaped and reopened
                        let quoted = path.display().to_string().replace('\'', r"'\''");
                        sh_buf.push_str(&format!("{name}='{quoted}'\n"));
                    }
                    let sh_path = work.path().join(".attrs.sh");
                    fs::write(&sh_path, sh_buf).expect("write .attrs.sh");
                    env_map.insert(
                        b"NIX_ATTRS_SH_FILE".to_vec(),
                        sh_path.as_os_str().as_bytes().to_vec(),
                    );
                }

                let mut proc_cmd = Command::new(builder);
                proc_cmd.env_clear().current_dir(work.path());
                for arg in &cmd_pb.args {
                    proc_cmd.arg(OsStr::from_bytes(arg));
                }
                for (k, v) in &env_map {
                    proc_cmd.env(OsStr::from_bytes(k), OsStr::from_bytes(v));
                }
                let res = proc_cmd.output().expect("execute BuildNode builder");
                assert!(
                    res.status.success(),
                    "BuildNode '{}' failed: stderr={}",
                    drv_name(build),
                    String::from_utf8_lossy(&res.stderr)
                );
                for (name, path) in &out_paths {
                    assert!(
                        path.exists(),
                        "expected output '{name}' at {}",
                        path.display()
                    );
                }
                realised_builds.insert(build.handle, out_paths);
            }
            eval_event::Event::TargetBinding(tb) => {
                resolved_targets.push((tb.root_handle, tb.outputs.clone()));
            }
            eval_event::Event::Summary(s) => {
                assert!(s.tree_complete);
                assert_eq!(s.source_node_count, 2);
                assert_eq!(s.build_node_count, 2);
                assert_eq!(s.target_count, 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    // Verify zero `.drv` ATerm files were ever written to the virtual store.
    for entry in fs::read_dir(&store_root).expect("read virtual store") {
        let name = entry.expect("entry").file_name();
        assert!(
            !name.to_string_lossy().ends_with(".drv"),
            "ATerm .drv file must not exist in store: {}",
            name.to_string_lossy()
        );
    }

    assert_eq!(resolved_targets.len(), 1);
    let (root_handle, requested_outputs) = &resolved_targets[0];
    assert_eq!(
        requested_outputs,
        &vec!["dev".to_string(), "out".to_string()]
    );
    let root_outs = &realised_builds[root_handle];

    let out_text = fs::read_to_string(&root_outs["out"]).expect("read app out");
    assert!(
        out_text.starts_with("app:dep:local-src-ok|inline-note-ok|pass-as-file-ok|"),
        "unexpected app out: {out_text}"
    );
    assert!(
        out_text.contains("\"tag\":\"structured-ok\""),
        "expected structuredAttrs JSON in app out: {out_text}"
    );
    let dev_text = fs::read_to_string(&root_outs["dev"]).expect("read app dev");
    assert_eq!(
        dev_text,
        "dev:dep:local-src-ok|inline-note-ok|pass-as-file-ok\n"
    );
}

/// The bindings of a `resolve` stream, each with its outputs and the name of
/// the build its root handle is, and the stream's summary without its wall
/// time; the stream's order and references are checked on the way.
#[allow(clippy::type_complexity)]
fn resolved(frames: &[EvalEvent]) -> (Vec<(Vec<String>, Vec<String>, String)>, pb::EvalSummary) {
    assert_valid_topological_stream(frames);
    let mut builds = HashMap::new();
    let (mut bound, mut summary) = (Vec::new(), None);
    for frame in frames {
        match frame.event.as_ref() {
            Some(eval_event::Event::BuildNode(b)) => {
                builds.insert(b.handle, drv_name(b).to_string());
            }
            Some(eval_event::Event::TargetBinding(t)) => {
                let name = builds.get(&t.root_handle).cloned().unwrap_or_default();
                bound.push((t.attr_path.clone(), t.outputs.clone(), name));
            }
            Some(eval_event::Event::Summary(s)) => {
                let mut s = (**s).clone();
                s.wall_ms = 0;
                summary = Some(s);
            }
            _ => {}
        }
    }
    (bound, summary.expect("EvalSummary"))
}

/// The targets and errors of a proto stream: `(attr_path, root build name)`
/// per `TargetBinding`, and `(attr_path, message)` per `TargetError`.
#[allow(clippy::type_complexity)]
fn bindings_and_errors(
    frames: &[EvalEvent],
) -> (Vec<(Vec<String>, String)>, Vec<(Vec<String>, String)>) {
    let mut builds = HashMap::new();
    let (mut bound, mut errors) = (Vec::new(), Vec::new());
    for frame in frames {
        match frame.event.as_ref() {
            Some(eval_event::Event::BuildNode(b)) => {
                builds.insert(b.handle, drv_name(b).to_string());
            }
            Some(eval_event::Event::TargetBinding(t)) => {
                let name = builds.get(&t.root_handle).cloned().unwrap_or_default();
                bound.push((t.attr_path.clone(), name));
            }
            Some(eval_event::Event::TargetError(e)) => {
                errors.push((e.attr_path.clone(), e.message.clone()));
            }
            _ => {}
        }
    }
    (bound, errors)
}

/// `eval-jobs --format proto` of `{ a = <a>; <name> = <later>; }` in one
/// fiber, which walks `a` first and streams it, dropping its typed payload,
/// before it evaluates the later job that reads `a`'s `.drv`.
fn after_a_is_streamed(name: &str, later: &str) -> Vec<EvalEvent> {
    let expr = format!(
        r#"
      let
        a = derivation {{ name = "a"; system = "x86_64-linux"; builder = "/bin/sh"; }};
      in {{
        a = a;
        {name} = derivation {{
          name = "{name}";
          system = "x86_64-linux";
          builder = "/bin/sh";
          {later}
        }};
      }}
    "#
    );
    let out = bin()
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--impure",
            "--workers",
            "1",
            "--format",
            "proto",
            "-E",
            &expr,
        ])
        .output()
        .expect("run proto");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);
    let (bound, errors) = bindings_and_errors(&frames);
    assert!(errors.is_empty(), "{errors:?}");
    let mut names: Vec<_> = bound.into_iter().map(|(_, n)| n).collect();
    names.sort();
    assert_eq!(names, ["a", name]);
    frames
}

#[test]
fn an_emitted_drv_is_read_back() {
    let frames = after_a_is_streamed("b", "text = builtins.readFile a.drvPath;");
    let b = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::BuildNode(b)) if drv_name(b) == "b" => Some(b),
            _ => None,
        })
        .expect("b's BuildNode");
    let text = b
        .command
        .as_option()
        .expect("command")
        .env
        .iter()
        .find(|v| v.key == b"text")
        .expect("text in b's env");
    assert!(text.value.starts_with(b"Derive("), "{:?}", text.value);
}

#[test]
fn an_emitted_drv_is_inlined_as_a_later_source() {
    let frames = after_a_is_streamed(
        "c",
        "aDrv = builtins.unsafeDiscardOutputDependency a.drvPath;",
    );
    let a_drv = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::SourceNode(s)) if s.store_path.name == "a.drv" => Some(s),
            _ => None,
        })
        .expect("a.drv as c's source");
    match &a_drv.origin {
        Some(pb::source_node::Origin::InlineContent(c)) => {
            assert!(c.content.starts_with(b"Derive("), "{:?}", c.content);
        }
        other => panic!("expected a.drv inline, got {other:?}"),
    }
}

/// A `.drv` taken as a source goes with the `.drv` files it names, and one
/// of them streamed and dropped before still has its text.
#[test]
fn a_drv_source_brings_an_emitted_drv_it_names() {
    let frames = after_a_is_streamed(
        "c",
        r#"bDrv = builtins.unsafeDiscardOutputDependency
          (derivation { name = "b"; system = "x86_64-linux"; builder = "/bin/sh"; dep = a; }).drvPath;"#,
    );
    for name in ["b.drv", "a.drv"] {
        let src = frames
            .iter()
            .find_map(|f| match f.event.as_ref() {
                Some(eval_event::Event::SourceNode(s)) if s.store_path.name == name => Some(s),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{name} as a source"));
        match &src.origin {
            Some(pb::source_node::Origin::InlineContent(c)) => {
                assert!(c.content.starts_with(b"Derive("), "{name}: {:?}", c.content);
            }
            other => panic!("expected {name} inline, got {other:?}"),
        }
    }
}

/// A `toFile` text whose name ends in `.drv` is the text this evaluation
/// recorded, not a derivation to read from a store.
#[test]
fn a_text_named_like_a_drv_is_its_text() {
    let expr = r#"{
      a = derivation {
        name = "a";
        system = "x86_64-linux";
        builder = "/bin/sh";
        notes = builtins.toFile "notes.drv" "hello";
      };
    }"#;
    let out = bin()
        .cmd()
        .args(["eval-jobs", "--quiet", "--format", "proto", "-E", expr])
        .output()
        .expect("run proto");
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);
    let (bound, errors) = bindings_and_errors(&frames);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(bound, [(vec!["a".to_string()], "a".to_string())]);
    let notes = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::SourceNode(s)) if s.store_path.name == "notes.drv" => Some(s),
            _ => None,
        })
        .expect("notes.drv as a source");
    assert_eq!(
        notes.content_address_method,
        EnumValue::Known(pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_TEXT)
    );
    match &notes.origin {
        Some(pb::source_node::Origin::InlineContent(c)) => assert_eq!(c.content, b"hello"),
        other => panic!("expected the text inline, got {other:?}"),
    }
}

/// `resolve` was asked for exactly its roots: one it cannot stream fails the
/// command, after the healthy ones are streamed.
#[test]
fn resolve_fails_when_a_root_cannot_be_streamed() {
    let missing = format!("/nix/store/{}-gone.drv", "0".repeat(32));
    let expr = format!(
        r#"{{
          ok = derivation {{ name = "ok"; system = "x86_64-linux"; builder = "/bin/sh"; }};
          gone = {{ type = "derivation"; drvPath = "{missing}"; outputName = "out"; }};
        }}"#
    );
    let out = bin()
        .cmd()
        .args([
            "plumbing", "resolve", "--walk", "get-drvs", "--format", "proto", "-E", &expr,
        ])
        .output()
        .expect("run plumbing resolve");
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (bound, errors) = bindings_and_errors(&decode_proto_stream(&out.stdout));
    assert_eq!(bound, [(vec!["ok".to_string()], "ok".to_string())]);
    assert_eq!(errors.len(), 1, "{errors:?}");
}

#[test]
fn a_native_builder_under_structured_attrs_is_a_target_error() {
    let iets = bin();
    let expr = r#"{
      ok = derivation { name = "ok"; system = "x86_64-linux"; builder = "/bin/sh"; };
      fetch = derivation {
        name = "fetched";
        system = "builtin";
        builder = "builtin:fetchurl";
        __structuredAttrs = true;
        url = "https://example.invalid/f";
        executable = true;
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
      };
    }"#;
    let out = iets
        .cmd()
        .args(["eval-jobs", "--quiet", "--format", "proto", "-E", expr])
        .output()
        .expect("run proto");
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);
    let (bound, errors) = bindings_and_errors(&frames);
    assert_eq!(
        bound,
        [(vec!["ok".to_string()], "ok".to_string())],
        "{errors:?}"
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0, ["fetch"]);
    assert!(errors[0].1.contains("__structuredAttrs"), "{}", errors[0].1);
}

#[test]
fn an_empty_outputs_to_install_binds_nothing() {
    let iets = bin();
    let expr = r#"(derivation { name = "p"; system = "x86_64-linux"; builder = "/bin/sh"; })
      // { meta.outputsToInstall = [ ]; }"#;
    let resolve = |format: &str| {
        let out = iets
            .cmd()
            .args([
                "plumbing",
                "resolve",
                "--walk",
                "to-install",
                "--format",
                format,
                "-E",
                expr,
            ])
            .output()
            .expect("run plumbing resolve");
        assert!(
            out.status.success(),
            "failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let json: serde_json::Value =
        serde_json::from_slice(&resolve("json")).expect("resolve json output");
    assert_eq!(json["roots"], serde_json::json!([]));
    let frames = decode_proto_stream(&resolve("proto"));
    assert_valid_topological_stream(&frames);
    let (bound, errors) = bindings_and_errors(&frames);
    assert!(
        bound.is_empty() && errors.is_empty(),
        "{bound:?} {errors:?}"
    );
}

#[test]
fn resolve_binds_the_fragment_and_the_components_below_it() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    fs::write(
        dir.path().join("flake.nix"),
        r#"{
          outputs = { self }:
            let mk = name: derivation { inherit name; system = "x86_64-linux"; builder = "/bin/sh"; };
            in {
              tool = mk "tool";
              # what `--prefixes package` would try first; `none` names `tool`
              packages.x86_64-linux.tool = mk "pkg-tool";
              "a.b" = { recurseForDerivations = true; c = mk "c"; };
            };
        }"#,
    )
    .expect("write flake.nix");
    fs::write(
        dir.path().join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    )
    .expect("write flake.lock");
    let resolve = |fragment: &str, walk: &str| {
        let out = iets
            .cmd()
            .current_dir(dir.path())
            .args([
                "plumbing",
                "resolve",
                "--option",
                "system",
                "x86_64-linux",
                "--prefixes",
                "none",
                "--walk",
                walk,
                "--format",
                "proto",
                &format!(".#{fragment}"),
            ])
            .output()
            .expect("run plumbing resolve");
        assert!(
            out.status.success(),
            "failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        bindings_and_errors(&decode_proto_stream(&out.stdout)).0
    };
    assert_eq!(
        resolve("tool", "context"),
        [(vec!["tool".to_string()], "tool".to_string())]
    );
    // a fragment that decodes to a leading `.` is already the path from the
    // outputs, and is not given a second one
    for exact in [".tool", "%2Etool"] {
        assert_eq!(
            resolve(exact, "context"),
            [(vec!["tool".to_string()], "tool".to_string())],
            "{exact}"
        );
    }
    // the walk joins `c` onto a prefix whose one component holds a dot
    assert_eq!(
        resolve(r#""a.b""#, "get-drvs"),
        [(vec!["a.b".to_string(), "c".to_string()], "c".to_string())]
    );
}

#[test]
fn an_aborted_worker_walk_is_not_a_complete_tree() {
    // workers restart by their peak RSS, which only Linux reports
    if iets::jobs::collector::peak_rss_mb() == 0 {
        return;
    }
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let raw = dir.path().join("raw.bin");
    fs::write(&raw, [0xff_u8, 0xfe]).expect("write raw name");
    // a name that is not UTF-8 stops the walk at the set that holds it
    let expr = format!(
        r#"{{
          ok = derivation {{ name = "ok"; system = "x86_64-linux"; builder = "/bin/sh"; }};
          set = {{ recurseForDerivations = true; }} // builtins.listToAttrs [
            {{ name = builtins.readFile {raw}; value = 1; }}
          ];
        }}"#,
        raw = nix_path(&raw)
    );
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, rbe_state, shutdown_tx) = spawn_mock_rbe(&rt);
    let out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--impure",
            "--submit",
            &endpoint,
            "--workers",
            "1",
            "--max-memory-size",
            "4096",
            "-E",
            &expr,
        ])
        .output()
        .expect("run submit workers");
    assert!(!out.status.success());
    {
        let st = rbe_state.lock().unwrap();
        let ends: Vec<_> = (st.received_summaries.iter())
            .filter(|(_, part, _)| !part)
            .collect();
        assert!(
            matches!(ends.as_slice(), [(_, _, false)]),
            "a run whose worker stopped early ended complete: {:?} {:?}",
            st.received_summaries,
            st.received_fatal_errors
        );
        assert!(
            st.received_fatal_errors.iter().any(|m| m.contains("UTF-8")),
            "{:?}",
            st.received_fatal_errors
        );
    }
    let _ = shutdown_tx.send(());
}

/// A flat `builtins.path` copy is a store object this evaluation added: it is
/// sent with its flat digest and bytes, not as a path the receiver already has.
#[test]
fn a_flat_path_is_an_inline_flat_source() {
    let iets = bin();
    let dir = tempdir().expect("tempdir");
    let file = dir.path().join("plain.txt");
    fs::write(&file, b"hi\n").expect("write fixture");
    let expr = format!(
        r#"{{
          a = derivation {{
            name = "a";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ (builtins.path {{ path = {path}; recursive = false; name = "f"; }}) ];
          }};
        }}"#,
        path = nix_path(&file)
    );
    let out = iets
        .cmd()
        .args([
            "eval-jobs",
            "--quiet",
            "--impure",
            "--format",
            "proto",
            "-E",
            &expr,
        ])
        .output()
        .expect("run flat path probe");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frames = decode_proto_stream(&out.stdout);
    assert_valid_topological_stream(&frames);
    let src = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::SourceNode(s)) if s.store_path.name == "f" => Some(s),
            _ => None,
        })
        .expect("the flat path is a source");
    assert_eq!(
        src.content_address_method,
        EnumValue::Known(pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_FLAT)
    );
    let flat = src
        .flat_digest
        .as_option()
        .expect("a flat source has its digest");
    assert_eq!(
        flat.algorithm,
        EnumValue::Known(pb::HashAlgorithm::HASH_ALGORITHM_SHA256)
    );
    // sha256 of "hi\n"
    let want = "98ea6e4f216f2fb4b69fff9b3a44842c38686ca685f3f55dc48c5d3fb1107be4";
    let want: Vec<u8> = (0..want.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&want[i..i + 2], 16).unwrap())
        .collect();
    assert_eq!(flat.raw_bytes, want);
    match &src.origin {
        Some(pb::source_node::Origin::InlineContent(c)) => assert_eq!(c.content, b"hi\n"),
        other => panic!("expected the file's bytes inline, got {other:?}"),
    }
}

/// A streamed `.drv` exists for its path with no context, as it did before
/// it was streamed and its typed payload dropped.
#[test]
fn an_emitted_drv_path_still_exists() {
    let frames = after_a_is_streamed(
        "b",
        "seen = builtins.pathExists (builtins.unsafeDiscardStringContext a.drvPath);",
    );
    assert_eq!(env_of(&frames, "b", b"seen"), b"1");
}

/// `outputOf` of a streamed `.drv` names its output as it did before.
#[test]
fn an_emitted_drv_is_read_by_output_of() {
    let frames = after_a_is_streamed(
        "b",
        r#"o = builtins.outputOf (builtins.unsafeDiscardOutputDependency a.drvPath) "out";"#,
    );
    let o = env_of(&frames, "b", b"o");
    assert!(o.ends_with(b"-a"), "{:?}", String::from_utf8_lossy(&o));
}

/// A `toFile` that names a streamed `.drv` sends that `.drv` as its text.
#[test]
fn an_emitted_drv_named_by_a_file_is_inlined() {
    let frames = after_a_is_streamed(
        "b",
        r#"note = builtins.toFile "note" (builtins.unsafeDiscardOutputDependency a.drvPath);"#,
    );
    let a_drv = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::SourceNode(s)) if s.store_path.name == "a.drv" => Some(s),
            _ => None,
        })
        .expect("a.drv behind note");
    match &a_drv.origin {
        Some(pb::source_node::Origin::InlineContent(c)) => {
            assert!(c.content.starts_with(b"Derive("), "{:?}", c.content);
        }
        other => panic!("expected a.drv inline, got {other:?}"),
    }
}

/// The value of `key` in the environment of the `BuildNode` named `name`.
fn env_of(frames: &[EvalEvent], name: &str, key: &[u8]) -> Vec<u8> {
    let b = frames
        .iter()
        .find_map(|f| match f.event.as_ref() {
            Some(eval_event::Event::BuildNode(b)) if drv_name(b) == name => Some(b),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{name}'s BuildNode"));
    let cmd = b.command.as_option().expect("command");
    let v = cmd.env.iter().find(|v| v.key == key);
    v.unwrap_or_else(|| panic!("{} in {name}'s env", String::from_utf8_lossy(key)))
        .value
        .clone()
}

/// A submitter dropped without `finish` closes its stream as an incomplete
/// tree; one finished closes it complete.
#[test]
fn a_dropped_submitter_is_not_a_complete_tree() {
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, rbe_state, shutdown_tx) = spawn_mock_rbe(&rt);
    let ev = Evaluator::new();
    let start = || {
        let state = LowerState::from_evaluator(&ev);
        iets::proto::client::EvalSubmitter::start(&endpoint, state, Vec::new(), false)
            .expect("start submitter")
    };
    drop(start());
    start().finish().expect("finish submitter");
    let summaries = rbe_state.lock().unwrap().received_summaries.clone();
    let complete: Vec<bool> = summaries.iter().map(|(_, _, c)| *c).collect();
    assert_eq!(complete, [false, true]);
    let _ = shutdown_tx.send(());
}

/// A target a `--submit` worker's stream could not lower is one of the
/// collector's errors, as one an error line reports is.
#[test]
fn a_submit_workers_lowering_error_is_counted() {
    if iets::jobs::collector::peak_rss_mb() == 0 {
        return;
    }
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (endpoint, _rbe_state, shutdown_tx) = spawn_mock_rbe(&rt);
    let expr = r#"{
      ok = derivation { name = "ok"; system = "x86_64-linux"; builder = "/bin/sh"; };
      fetch = derivation {
        name = "fetched";
        system = "builtin";
        builder = "builtin:fetchurl";
        __structuredAttrs = true;
        url = "https://example.invalid/f";
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
      };
    }"#;
    let out = bin()
        .cmd()
        .args([
            "eval-jobs",
            "--submit",
            &endpoint,
            "--max-memory-size",
            "1",
            "--workers",
            "1",
            "-E",
            expr,
        ])
        .output()
        .expect("run submit workers");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains(", 1 errors,"), "{stderr}");
    let _ = shutdown_tx.send(());
}
