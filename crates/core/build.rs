use std::path::{Path, PathBuf};
use std::process::Command;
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
    println!("cargo:rerun-if-env-changed=PROTOC");
    tonic_prost_build::configure()
        .build_server(false)
        .build_client(true)
        // The service has its own `Connect` RPC (the worker-protocol tunnel),
        // whose generated method would clash with the transport constructor.
        .build_transport(false)
        .compile_protos(&["proto/nix_remote.proto"], &["proto"])?;

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").ok_or("OUT_DIR not set")?);
    let descriptor_path = out_dir.join("iets.eval.v1.binpb");
    let protoc = env::var_os("PROTOC").unwrap_or_else(|| "protoc".into());
    let status = Command::new(&protoc)
        .arg("-Iproto")
        .arg("--include_imports")
        .arg("--descriptor_set_out")
        .arg(&descriptor_path)
        .arg("proto/iets/eval/v1/eval.proto")
        .status()
        .map_err(|e| format!("failed to run {}: {e}", Path::new(&protoc).display()))?;
    if !status.success() {
        return Err(format!("protoc exited with {status}").into());
    }
    buffa_build::Config::new()
        .descriptor_set(&descriptor_path)
        .files(&["iets/eval/v1/eval.proto"])
        .out_dir(&out_dir)
        .file_per_package(true)
        .use_bytes_type()
        .generate_views(true)
        .generate_json(false)
        // A `HashMap` would encode the same message differently in each run.
        .map_type(buffa_build::MapRepr::BTreeMap)
        .compile()?;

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
