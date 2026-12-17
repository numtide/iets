//! tests/errors/*.nix: what an evaluation error prints. Each case is one
//! expression and its expected stderr, `<stem>.err.exp`, so a change to the
//! error text reads as a diff of that file. `IETS_BLESS=1` writes the files
//! instead of comparing.
//!
//! `-I errlib=DIR` names a directory outside the repository holding
//! `deep.nix`, so its frames are not the user's. Its trace is long: a
//! recursion, whose frames repeat, under a chain of calls, whose frames
//! do not.
//!
//! The cases in tests/errors/store/ also get a store of their own, as
//! `NIX_STORE_DIR`, holding one tree that `-I storelib=DIR` names: its
//! files are labelled `<storelib>`, and the text ends with a `sources`
//! section. They run on Unix only, as tests/e2e_provenance.rs does.

mod hermetic;

use hermetic::{Iets, bin};
use iets::sys::path_to_internal;
use rstest::rstest;
use std::path::{Path, PathBuf};
use std::{env, fs};

const DEEP: &str = r#"let
  go = n: if n == 0 then throw "bottom" else { v = go (n - 1); }.v;
  f1 = n: go n;
  f2 = n: f1 n;
  f3 = n: f2 n;
  f4 = n: f3 n;
  f5 = n: f4 n;
  f6 = n: f5 n;
  f7 = n: f6 n;
  f8 = n: f7 n;
in
f8
"#;

/// The tree in a store case's store, and its one file.
const TREE: &str = "5nkhmqz763hkvibmrjbwfapcvva1zmcx-source";
#[cfg(unix)]
const LIB: &str = r#"rec {
  check = x: if x > 2 then throw "${toString x} is over 2" else x;
  checkAll = xs: map check xs;
  checkIn = x: builtins.addErrorContext "while checking ${toString ./lib.nix}" (check x);
  go = n: if n == 0 then throw "bottom" else { v = go (n - 1); }.v;
  f1 = n: go n;
  f2 = n: f1 n;
  f3 = n: f2 n;
  f4 = n: f3 n;
  f5 = n: f4 n;
  f6 = n: f5 n;
  f7 = n: f6 n;
  f8 = n: f7 n;
}
"#;

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn flags_of(dir: &str, stem: &str) -> Vec<String> {
    fs::read_to_string(tests_dir().join(format!("{dir}/{stem}.flags")))
        .map(|t| {
            let line = t.lines().next().unwrap_or("");
            line.split_whitespace().map(String::from).collect()
        })
        .unwrap_or_default()
}

fn internal(p: &Path) -> String {
    String::from_utf8_lossy(&path_to_internal(p)).into_owned()
}

/// The stderr of the case `dir/stem.nix`, with the temporary directory as
/// `/errlib`, `store` as `/store` and the tests directory as `/pwd`.
fn stderr_of(bin: &Iets, dir: &str, stem: &str, store: Option<&Path>) -> String {
    let lib = tempfile::tempdir().expect("create a temporary directory");
    fs::write(lib.path().join("deep.nix"), DEEP).expect("write deep.nix");
    let mut cmd = bin.cmd();
    cmd.current_dir(tests_dir())
        .args(["eval", "--impure", "--strict", "-I"])
        .arg(format!("errlib={}", lib.path().display()));
    if let Some(store) = store {
        cmd.env("NIX_STORE_DIR", store)
            .arg("-I")
            .arg(format!("storelib={}", store.join(TREE).display()));
    }
    let out = cmd
        .args(flags_of(dir, stem))
        .arg(format!("{dir}/{stem}.nix"))
        .output()
        .expect("run iets");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{stem}: want exit code 1; stderr:\n{err}"
    );
    let mut err = err.into_owned();
    if let Some(store) = store {
        err = err.replace(&internal(store), "/store");
    }
    let real = lib
        .path()
        .canonicalize()
        .expect("canonical temporary directory");
    for p in [lib.path(), real.as_path()] {
        err = err.replace(&internal(p), "/errlib");
    }
    err.replace(&internal(&tests_dir()), "/pwd")
}

/// Compares the stderr of the case at `path`, in `dir`, with its
/// `.err.exp`, or writes it there under `IETS_BLESS`.
fn check(bin: &Iets, dir: &str, path: &Path, store: Option<&Path>) {
    let stem = path.file_stem().unwrap().to_str().unwrap();
    let got = stderr_of(bin, dir, stem, store);
    let got = got.trim_end_matches('\n');
    let exp = path.with_extension("err.exp");
    if env::var_os("IETS_BLESS").is_some() {
        fs::write(&exp, format!("{got}\n")).expect("write the expected stderr");
        return;
    }
    let want = fs::read_to_string(&exp).unwrap_or_default();
    let want = want.trim_end_matches('\n');
    if got != want {
        let at = got.lines().zip(want.lines()).position(|(g, w)| g != w);
        panic!(
            "{stem}: stderr differs from {} (first at line {}); run with IETS_BLESS=1 and read the diff\n--- got\n{got}\n--- want\n{want}",
            exp.display(),
            at.map_or_else(|| "end".into(), |i| (i + 1).to_string()),
        );
    }
}

// a new case shows up after `touch tests/errors.rs`
#[rstest]
fn errors(bin: Iets, #[files("tests/errors/*.nix")] path: PathBuf) {
    check(&bin, "errors", &path, None);
}

#[cfg(unix)]
#[rstest]
fn store_errors(bin: Iets, #[files("tests/errors/store/*.nix")] path: PathBuf) {
    let store = tempfile::tempdir().expect("create a temporary store");
    // macOS's temporary directory is under a link, /var
    let dir = store.path().canonicalize().expect("canonical store");
    fs::create_dir(dir.join(TREE)).expect("create the tree");
    fs::write(dir.join(TREE).join("lib.nix"), LIB).expect("write lib.nix");
    check(&bin, "errors/store", &path, Some(&dir));
}
