use std::path::Path;
use std::{env, error, fs};

use buffa_codegen::{BytesRepr, CodeGenConfig, MapRepr};
use sha2::{Digest, Sha256};

/// Hashes every file under `dir` in path order into `h`, so the id changes with any source
/// edit and stays the same for an unchanged tree (the nix build stays reproducible).
fn hash_tree(h: &mut Sha256, dir: &Path) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            hash_tree(h, &p);
        } else if let Ok(bytes) = fs::read(&p) {
            h.update(p.to_string_lossy().as_bytes());
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
        }
    }
}

fn main() -> Result<(), Box<dyn error::Error>> {
    println!("cargo::rerun-if-env-changed=PROTOC");
    tonic_prost_build::configure()
        .build_server(false)
        .build_client(true)
        // The service has its own `Connect` RPC (the worker-protocol tunnel),
        // whose generated method would clash with the transport constructor.
        .build_transport(false)
        .compile_protos(&["proto/nix_remote.proto"], &["proto"])?;

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("wasi") {
        let mut buffa = CodeGenConfig::default();
        buffa.bytes_fields.push((".".into(), BytesRepr::Bytes));
        // A `HashMap` would encode the same message differently in each run.
        buffa.map_fields.push((".".into(), MapRepr::BTreeMap));
        // iets produces and consumes these messages directly rather than
        // proxying them; omitting unknown-field vectors shrinks every struct.
        buffa.preserve_unknown_fields = false;
        buffa.generate_with_setters = false;
        // Keep hot, small, non-recursive oneofs inline to avoid per-entry Box
        // allocations when streaming large source trees and derivation outputs.
        buffa.unboxed_oneof_fields.extend(
            [
                ".nix.store.v1.TreeEntry",
                ".nix.build.v1.Output",
                ".nix.eval.v1.SourceNode",
                ".nix.eval.v1.SubmitResponse",
                ".nix.store.v1.ObjectHeader",
                ".nix.store.v1.EnsureResult",
                ".nix.build.v1.BuildResponse",
                ".nix.build.v1.BuildFinished",
            ]
            .map(String::from),
        );
        connectrpc_build::Config::new()
            .files(&[
                "proto/nix/store/v1/store.proto",
                "proto/nix/build/v1/build.proto",
                "proto/nix/eval/v1/eval.proto",
            ])
            .includes(&["proto"])
            .buffa_config(buffa)
            .file_per_package(true)
            .generate_json(false)
            .include_file("_connectrpc.rs")
            .compile()?;
    }

    for p in [
        "src",
        "proto",
        "build.rs",
        "../sys",
        "../syntax",
        "../store",
        "../../Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={p}");
    }
    let mut h = Sha256::new();
    hash_tree(&mut h, Path::new("src"));
    for lower in ["../sys", "../syntax", "../store"] {
        hash_tree(&mut h, Path::new(lower));
    }
    hash_tree(&mut h, Path::new("proto"));
    for f in ["../../Cargo.lock", "build.rs"] {
        h.update(fs::read(f).unwrap_or_default());
    }
    let id: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    println!("cargo:rustc-env=IETS_BUILD_ID={id}");
    Ok(())
}
