//! For macOS, this compiles `src/macos/cxx.cc` with the compiler of the environment.

use std::env::var;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    const SOURCE: &str = "src/macos/cxx.cc";
    println!("cargo::rerun-if-changed={SOURCE}");
    println!("cargo::rerun-if-env-changed=CXX");
    println!("cargo::rerun-if-env-changed=AR");
    let folder = var("OUT_DIR").expect("a folder");
    let (object, library) = (format!("{folder}/cxx.o"), format!("{folder}/libnixcore-cxx.a"));
    run(&program("CXX", "c++"), &["-std=c++23", "-O2", "-Wall", "-c", SOURCE, "-o", &object]);
    _ = std::fs::remove_file(&library);
    run(&program("AR", "ar"), &["crs", &library, &object]);
    println!("cargo::rustc-link-search=native={folder}");
    println!("cargo::rustc-link-lib=static=nixcore-cxx");
    println!("cargo::rustc-link-lib=c++");
}

fn program(variable: &str, default: &str) -> String {
    var(variable).unwrap_or(default.to_string())
}

fn run(program: &str, arguments: &[&str]) {
    let status = Command::new(program).args(arguments).status();
    assert!(status.as_ref().is_ok_and(|status| status.success()), "{program}: {status:?}");
}
