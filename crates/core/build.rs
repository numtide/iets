use std::path::Path;
use std::{error, fs};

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
    let fds = protox::compile(["nix_remote.proto", "iets/eval/v1/eval.proto"], ["proto"])?;
    tonic_prost_build::configure()
        .build_server(false)
        .build_client(true)
        // The service has its own `Connect` RPC (the worker-protocol tunnel),
        // whose generated method would clash with the transport constructor.
        .build_transport(false)
        // A `HashMap` would encode the same message differently in each run.
        .btree_map(".iets.eval")
        .compile_fds(fds)?;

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
