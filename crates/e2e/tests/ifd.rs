//! A read of a derivation output that is already in the store, under a
//! store directory of the test's own, with no daemon. tests/e2e_ifd.rs has
//! the builds.

use iets_e2e::hermetic;

use hermetic::{Iets, bin};
use rstest::rstest;
use std::fs;
use std::path::Path;
use std::process::Output;
use tempfile::tempdir;

/// `"hello"\n`, the content of the fixed output.
const HELLO_SHA256: &str = "0n1p3c7pvgamwbaan7r2rmk10jxs8wy45h7mbc89y4x44nyr1z0i";

/// The store directory in the evaluator's form, so a store path string is
/// absolute on Windows too: `C:\x` is `/C:/x` there (src/sys/winpath.rs).
fn store_dir(dir: &Path) -> String {
    let s = dir.join("store").to_str().unwrap().replace('\\', "/");
    if s.starts_with('/') {
        s
    } else {
        format!("/{s}")
    }
}

fn iets(bin: &Iets, dir: &Path, args: &[&str]) -> Output {
    bin.cmd()
        .args(args)
        .current_dir(dir)
        .env("NIX_STORE_DIR", store_dir(dir))
        .env("IETS_CACHE_DIR", dir.join("cache"))
        .output()
        .expect("run iets")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn fails_unbuilt(o: &Output) {
    let err = text(&o.stderr);
    assert!(!o.status.success(), "{err}");
    assert!(err.contains("is not built"), "{err}");
}

#[rstest]
fn an_output_in_the_store_is_read(bin: Iets) {
    let d = tempdir().unwrap();
    let dir = d.path();
    fs::create_dir(dir.join("store")).unwrap();
    fs::write(
        dir.join("drv.nix"),
        format!(
            "derivation {{ name = \"x.nix\"; system = \"s\"; builder = \"b\"; outputHashMode = \"flat\"; outputHashAlgo = \"sha256\"; outputHash = \"{HELLO_SHA256}\"; }}\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("out.nix"), "(import ./drv.nix).outPath\n").unwrap();
    fs::write(dir.join("read.nix"), "import (import ./drv.nix)\n").unwrap();

    let o = iets(&bin, dir, &["eval", "--raw", "out.nix"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let out = text(&o.stdout);

    fails_unbuilt(&iets(&bin, dir, &["eval", "read.nix"]));

    let file = dir.join("store").join(out.rsplit('/').next().unwrap());
    fs::write(&file, "\"hello\"\n").unwrap();
    for _ in 0..2 {
        let o = iets(&bin, dir, &["eval", "read.nix"]);
        let err = text(&o.stderr);
        assert!(o.status.success(), "{err}");
        assert_eq!(text(&o.stdout).trim_end(), "\"hello\"");
        assert!(!err.contains("warning"), "{err}");
    }

    let off = ["--option", "allow-import-from-derivation", "false"];
    let o = iets(
        &bin,
        dir,
        &[&["eval"], off.as_slice(), &["read.nix"]].concat(),
    );
    let err = text(&o.stderr);
    assert!(!o.status.success(), "{err}");
    assert!(
        err.contains("because the option 'allow-import-from-derivation' is disabled"),
        "{err}"
    );

    // a hit needs no output
    fs::remove_file(&file).unwrap();
    let o = iets(&bin, dir, &["eval", "read.nix"]);
    assert_eq!(
        text(&o.stdout).trim_end(),
        "\"hello\"",
        "{}",
        text(&o.stderr)
    );
    fails_unbuilt(&iets(
        &bin,
        dir,
        &["eval", "--no-tracing-cache", "read.nix"],
    ));
}

#[rstest]
fn cached_external_output_requires_its_derivation(bin: Iets) {
    let d = tempdir().unwrap();
    let dir = d.path();
    let store = dir.join("store");
    fs::create_dir(&store).unwrap();
    let setup = iets(
        &bin,
        dir,
        &[
            "eval",
            "--json",
            "--dump-drvs",
            store.to_str().unwrap(),
            "-E",
            r#"let p = derivation { name = "external"; system = "s"; builder = "b"; };
               in [p.drvPath p.outPath]"#,
        ],
    );
    assert!(setup.status.success(), "{}", text(&setup.stderr));
    let [drv, out]: [String; 2] = serde_json::from_slice(&setup.stdout).unwrap();
    let on_disk = |p: &str| store.join(p.rsplit('/').next().unwrap());
    fs::write(on_disk(&out), "value").unwrap();
    fs::write(
        dir.join("read.nix"),
        format!(r#"builtins.readFile (builtins.appendContext "{out}" {{ "{drv}" = {{ outputs = ["out"]; }}; }})"#),
    )
    .unwrap();

    let read = || iets(&bin, dir, &["eval", "--raw", "--timings", "read.nix"]);
    let cold = iets(&bin, dir, &["eval", "--raw", "--no-cache", "read.nix"]);
    assert_eq!(cold.stdout, b"value", "{}", text(&cold.stderr));
    let cold = read();
    assert_eq!(cold.stdout, b"value", "{}", text(&cold.stderr));
    let warm = read();
    assert_eq!(warm.stdout, b"value");
    assert!(
        text(&warm.stderr).contains("cache: hit"),
        "{}",
        text(&warm.stderr)
    );

    let recipe = on_disk(&drv);
    let original = fs::read(&recipe).unwrap();
    fs::write(&recipe, "not an ATerm").unwrap();
    fails_unbuilt(&read());
    fs::write(&recipe, original).unwrap();
    assert_eq!(read().stdout, b"value");
    fs::remove_file(recipe).unwrap();
    fails_unbuilt(&read());
}
