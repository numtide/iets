//! tests/errors/*.nix: what an evaluation error prints. Each case is one
//! expression and its expected stderr, `<stem>.err.exp`, so a change to the
//! error text reads as a diff of that file. `IETS_BLESS=1` writes the files
//! instead of comparing.
//!
//! `-I errlib=DIR` names a directory outside the repository holding
//! `deep.nix`, so its frames are not the user's. Its trace is long: a
//! recursion, whose frames repeat, under a chain of calls, whose frames
//! do not.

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

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn flags_of(stem: &str) -> Vec<String> {
    fs::read_to_string(tests_dir().join(format!("errors/{stem}.flags")))
        .map(|t| {
            let line = t.lines().next().unwrap_or("");
            line.split_whitespace().map(String::from).collect()
        })
        .unwrap_or_default()
}

fn internal(p: &Path) -> String {
    String::from_utf8_lossy(&path_to_internal(p)).into_owned()
}

/// The stderr of the case, with the temporary directory as `/errlib` and
/// the tests directory as `/pwd`.
fn stderr_of(bin: &Iets, stem: &str) -> String {
    let lib = tempfile::tempdir().expect("create a temporary directory");
    fs::write(lib.path().join("deep.nix"), DEEP).expect("write deep.nix");
    let out = bin
        .cmd()
        .current_dir(tests_dir())
        .args(["eval", "--impure", "--strict", "-I"])
        .arg(format!("errlib={}", lib.path().display()))
        .args(flags_of(stem))
        .arg(format!("errors/{stem}.nix"))
        .output()
        .expect("run iets");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{stem}: want exit code 1; stderr:\n{err}"
    );
    let mut err = err.into_owned();
    let real = lib
        .path()
        .canonicalize()
        .expect("canonical temporary directory");
    for p in [lib.path(), real.as_path()] {
        err = err.replace(&internal(p), "/errlib");
    }
    err.replace(&internal(&tests_dir()), "/pwd")
}

// a new case shows up after `touch tests/errors.rs`
#[rstest]
fn errors(bin: Iets, #[files("tests/errors/*.nix")] path: PathBuf) {
    let stem = path.file_stem().unwrap().to_str().unwrap();
    let got = stderr_of(&bin, stem);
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
