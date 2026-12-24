//! `builtins.fetchurl` of a `file://` URL, against the store paths and the
//! messages of `nix eval` (Nix 2.36.0) for the same file.

use iets_e2e::hermetic;

use hermetic::{Iets, bin, ok, stderr, stdout};
use rstest::{fixture, rstest};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::{TempDir, tempdir};

const BYTES: &[u8] = b"hello fetchurl\n";
const SHA256: &str = "113a52l57f2jv9fh9igj2xh2mi0is40flxbkqi69wbh7nlybkcbm";

/// The `file://` URL of a path. Windows drives come after a third slash and
/// backslashes would read as escapes in the Nix string that carries it.
fn file_url(p: &Path) -> String {
    let p = p.display().to_string().replace('\\', "/");
    if p.starts_with('/') {
        format!("file://{p}")
    } else {
        format!("file:///{p}")
    }
}

/// `hello.txt` in a directory of its own, its URL, and iets with a cache
/// beside it.
struct Scratch {
    bin: Iets,
    _dir: TempDir,
    /// The directory resolved, as the URL and the cwd must agree on its text:
    /// `/var` is a link on macOS, `TEMP` a short name on Windows runners.
    root: PathBuf,
    url: String,
}

#[fixture]
fn scratch(bin: Iets) -> Scratch {
    let dir = tempdir().unwrap();
    let root = iets_sys::fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("hello.txt"), BYTES).unwrap();
    let url = format!("{}/hello.txt", file_url(&root));
    Scratch {
        bin,
        _dir: dir,
        root,
        url,
    }
}

impl Scratch {
    fn hello(&self) -> PathBuf {
        self.root.join("hello.txt")
    }

    fn run(&self, offline: bool, args: &[&str]) -> Output {
        let mut c = self.bin.cmd();
        // the directory is the project, so a pure run may fetch the file
        c.args(args)
            .current_dir(&self.root)
            .env("IETS_CACHE_DIR", self.root.join("cache"))
            .env("IETS_CACHE", "0");
        if offline {
            c.env("IETS_OFFLINE", "1");
        }
        c.output().expect("run iets")
    }

    fn eval(&self, offline: bool, flags: &[&str], expr: &str) -> Output {
        let mut args = vec!["eval", "--raw"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--expr", expr]);
        self.run(offline, &args)
    }
}

#[rstest]
fn a_hashed_fetch_has_the_store_path_nix_gives(scratch: Scratch) {
    let url = &scratch.url;
    let call = format!(r#"builtins.fetchurl {{ url = "{url}"; sha256 = "{SHA256}"; }}"#);
    let flag = scratch.root.join("flag-cache");
    let cd = ["--cache-dir", flag.to_str().unwrap()];

    let o = scratch.eval(false, &cd, &call);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(
        stdout(&o),
        "/nix/store/3ay25cl2lpykmx07i7m22qxz7zwzqmvy-hello.txt"
    );

    // the input store under --cache-dir holds it now: no download, and the
    // bytes read back
    fs::remove_file(scratch.hello()).unwrap();
    let o = scratch.eval(true, &cd, &format!("builtins.readFile ({call})"));
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(o.stdout, BYTES);
    assert!(!scratch.root.join("cache/inputs").exists());

    let named =
        format!(r#"builtins.fetchurl {{ url = "{url}"; sha256 = "{SHA256}"; name = "x"; }}"#);
    fs::write(scratch.hello(), BYTES).unwrap();
    let o = scratch.eval(false, &[], &named);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "/nix/store/wi98cklj3li90ii41aggl9mf0w3nqp5y-x");
}

#[rstest]
fn a_flat_fetch_rechecks_the_store_before_using_the_url(scratch: Scratch) {
    let store = scratch.root.join("store");
    fs::create_dir(&store).unwrap();
    let expr = format!(
        r#"builtins.fetchurl {{ url = "{}"; sha256 = "{SHA256}"; }}"#,
        scratch.url
    );
    let fetch = |cache: &str| {
        scratch
            .bin
            .cmd()
            .current_dir(&scratch.root)
            .env("IETS_CACHE_DIR", scratch.root.join(cache))
            .env("NIX_STORE_DIR", &store)
            .env("NIX_STATE_DIR", scratch.root.join("state"))
            .args(["eval", "--impure", "--raw", "--timings", "--expr", &expr])
            .output()
            .unwrap()
    };
    // Learn its path from a genuine fetch into a separate input store.
    let supplied = fetch("seed");
    assert!(supplied.status.success(), "{}", stderr(&supplied));
    assert!(
        stderr(&supplied).contains("cache: wrote"),
        "{}",
        stderr(&supplied)
    );
    let expected = PathBuf::from(stdout(&supplied));
    assert_eq!(expected.parent(), Some(store.as_path()));
    fs::remove_file(scratch.hello()).unwrap();
    fs::write(&expected, BYTES).unwrap();
    let physical = fetch("test-cache");
    assert!(physical.status.success(), "{}", stderr(&physical));
    assert_eq!(physical.stdout, supplied.stdout);

    // No local daemon. The file still exists but no longer has the pinned hash,
    // so the current fetch must try the now-missing URL.
    fs::write(&expected, b"wrong").unwrap();
    let changed = fetch("test-cache");
    assert!(!changed.status.success());
    assert!(
        stderr(&changed).contains("unable to download"),
        "{}",
        stderr(&changed)
    );

    // While the physical file is absent, the verified managed input can be reused.
    fs::remove_file(&expected).unwrap();
    let from_pack = fetch("seed");
    assert!(from_pack.status.success(), "{}", stderr(&from_pack));
    let hit = fetch("seed");
    assert_eq!(hit.stdout, supplied.stdout);
    assert!(stderr(&hit).contains("cache: hit"), "{}", stderr(&hit));
    fs::write(&expected, BYTES).unwrap();
    let appeared = fetch("seed");
    assert_eq!(appeared.stdout, hit.stdout);
    assert!(
        !stderr(&appeared).contains("cache: hit"),
        "{}",
        stderr(&appeared)
    );
    let checked = fetch("seed");
    assert!(
        stderr(&checked).contains("cache: hit"),
        "{}",
        stderr(&checked)
    );
}

#[rstest]
fn a_live_empty_input_reads_after_collection(scratch: Scratch) {
    let empty = scratch.root.join("empty");
    fs::write(&empty, b"").unwrap();
    let expr = format!(
        r#"builtins.hashFile "sha256" (builtins.fetchurl {{ url = "{}"; name = "iets-empty-gc-test"; sha256 = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; }})"#,
        file_url(&empty)
    );
    let eval = || {
        ok(scratch.bin.cmd().current_dir(&scratch.root).args([
            "eval",
            "--raw",
            "--impure",
            "--no-tracing-cache",
            "--expr",
            &expr,
        ]))
    };
    let before = eval();
    ok(scratch.bin.cmd().args(["cache", "gc", "--ttl", "30"]));
    assert_eq!(eval().stdout, before.stdout);
}

#[rstest]
fn a_wrong_hash_is_refused_with_the_hash_the_file_has(scratch: Scratch) {
    let url = &scratch.url;
    let zero = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let o = scratch.eval(
        false,
        &[],
        &format!(r#"builtins.fetchurl {{ url = "{url}"; sha256 = "{zero}"; name = "y"; }}"#),
    );
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let want = format!(
        "error: hash mismatch in file downloaded from '{url}':\n  \
         specified: sha256:0000000000000000000000000000000000000000000000000000\n  \
         got:       sha256:{SHA256}\n"
    );
    assert!(stderr(&o).starts_with(&want), "{}", stderr(&o));
}

#[rstest]
fn without_a_hash_only_an_impure_evaluation_fetches(scratch: Scratch) {
    let url = &scratch.url;
    let call = format!(r#"builtins.fetchurl "{url}""#);
    let o = scratch.eval(false, &[], &call);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let want = format!(
        "error: 'fetchurl' requires a 'sha256' argument: run 'iets prefetch {url}' and pass the hash as 'sha256'"
    );
    assert!(stderr(&o).starts_with(&want), "{}", stderr(&o));

    const PATH: &str = "/nix/store/3ay25cl2lpykmx07i7m22qxz7zwzqmvy-hello.txt";
    let o = scratch.eval(false, &["--impure"], &call);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), PATH);
    let read = format!("builtins.readFile ({call})");
    let o = scratch.eval(false, &["--impure"], &read);
    assert_eq!(
        stdout(&o).as_bytes(),
        BYTES.trim_ascii_end(),
        "{}",
        stderr(&o)
    );

    let o = scratch.run(false, &["prefetch", url]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let sri = stdout(&o);
    let o = scratch.eval(
        false,
        &[],
        &format!(r#"builtins.fetchurl {{ url = "{url}"; sha256 = "{sri}"; }}"#),
    );
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), PATH);
}
