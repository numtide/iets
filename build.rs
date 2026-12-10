use std::path::Path;
use std::{env, error, fs};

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
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("wasi") {
        let fds = protox::compile(["nix_remote.proto"], ["proto"])?;
        tonic_prost_build::configure()
            .build_server(false)
            .build_client(true)
            // The service has its own `Connect` RPC (the worker-protocol tunnel),
            // whose generated method would clash with the transport constructor.
            .build_transport(false)
            .compile_fds(fds)?;

        // Typed ConnectRPC + Buffa schema for ATerm-less instantiation
        // (`iets.eval.v1`), compiled in pure Rust via protox with no `protoc`.
        let mut eval_compiler = protox::Compiler::new(["proto"])?;
        eval_compiler
            .include_imports(true)
            .include_source_info(true);
        eval_compiler.open_files(["iets/eval/v1/eval.proto"])?;
        let eval_fds_bytes = eval_compiler.encode_file_descriptor_set();
        let out_dir = env::var("OUT_DIR")?;
        let fds_path = Path::new(&out_dir).join("iets_eval_v1.fds.bin");
        fs::write(&fds_path, eval_fds_bytes)?;
        connectrpc_build::Config::new()
            .descriptor_set(&fds_path)
            .files(&["iets/eval/v1/eval.proto"])
            .file_per_package(true)
            .generate_json(true)
            .emit_rerun_directives(false)
            .include_file("_iets_connectrpc.rs")
            .compile()?;
    }

    for p in ["src", "proto", "Cargo.lock", "build.rs"] {
        println!("cargo:rerun-if-changed={p}");
    }
    let mut h = Sha256::new();
    hash_tree(&mut h, Path::new("src"));
    hash_tree(&mut h, Path::new("proto"));
    for f in ["Cargo.lock", "build.rs"] {
        h.update(fs::read(f).unwrap_or_default());
    }
    let id: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    println!("cargo:rustc-env=IETS_BUILD_ID={id}");
    let version = env::var("CARGO_PKG_VERSION")?;
    println!("cargo:rustc-env=IETS_VERSION=iets {version}");
    Ok(())
}
