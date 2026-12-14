//! nix-eval-jobs and `iets eval-jobs` with every supported flag combination
//! on the jobsets in tests/evaljobs. The outputs are compared per line, with
//! keys sorted, error text replaced by `true` and timings dropped.
//!
//! Needs `IETS_TEST_NIX_EVAL_JOBS`. The cases that import nixpkgs also need
//! `IETS_TEST_NIXPKGS`.
#![cfg(unix)]

mod e2e;
mod hermetic;

use hermetic::{Iets, bin};
use rstest::rstest;

use iets::store::hash::{HashAlgo, hash_bytes};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
#[cfg(target_os = "linux")]
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::{fd::AsRawFd, unix::process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::str;

use e2e::{Store, ok, stderr};
use serde_json::Value;

struct Ctx {
    s: Store,
    nej: String,
    dir: PathBuf,
}

/// The fixtures, copied into a git repo: the flake imports `../ci.nix`.
fn setup() -> Option<Ctx> {
    let Ok(nej) = env::var("IETS_TEST_NIX_EVAL_JOBS") else {
        eprintln!("skipped: IETS_TEST_NIX_EVAL_JOBS unset");
        return None;
    };
    let s = Store::start_with(&[])?;
    let dir = s.dir().join("evaljobs");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/evaljobs"),
        &dir,
    );
    for args in [&["init", "-q"][..], &["add", "."]] {
        ok(Command::new("git").args(args).current_dir(&dir));
    }
    Some(Ctx { s, nej, dir })
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        match e.file_type().unwrap().is_dir() {
            true => copy_dir(&e.path(), &to.join(e.file_name())),
            false => drop(fs::copy(e.path(), to.join(e.file_name())).unwrap()),
        }
    }
}

impl Ctx {
    fn nej(&self, args: &[String]) -> Command {
        let mut c = self.s.nix(&self.nej);
        c.args(["--extra-experimental-features", "nix-command flakes"])
            .args(args)
            .current_dir(&self.dir);
        c
    }

    /// iets evaluates a file purely and nix-eval-jobs follows nix.conf, so a
    /// file case gets `--impure` on the iets side. `--flake` is pure in both.
    fn iets(&self, args: &[String]) -> Command {
        let mut c = self.s.iets();
        c.arg("eval-jobs");
        if !args.iter().any(|a| a == "--flake" || a == "--impure") {
            c.arg("--impure");
        }
        c.args(args).current_dir(&self.dir);
        c
    }
}

fn run(mut c: Command, stdin: Option<&Path>) -> Output {
    c.stdin(match stdin {
        Some(p) => Stdio::from(File::open(p).unwrap()),
        None => Stdio::null(),
    });
    c.output().unwrap()
}

fn norm(o: &Output) -> Vec<String> {
    let mut lines: Vec<String> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(|l| {
            let mut v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"));
            let m = v.as_object_mut().unwrap();
            m.remove("stats");
            if m.contains_key("error") {
                m.insert("error".into(), Value::Bool(true));
            }
            v.to_string()
        })
        .collect();
    lines.sort();
    lines
}

/// Both tools get `args`. `GCROOTS` becomes a dir per tool, whose entries
/// are compared too.
fn check(c: &Ctx, name: &str, args: &[String], stdin: Option<&str>) -> Result<(), String> {
    let gc = |tool: &str| {
        let d = c.s.dir().join(format!("{name}.{tool}-gc"));
        fs::create_dir_all(&d).unwrap();
        d
    };
    let (ngc, igc) = (gc("nej"), gc("iets"));
    let sub = |d: &Path| -> Vec<String> {
        args.iter()
            .map(|a| a.replace("GCROOTS", d.to_str().unwrap()))
            .collect()
    };
    let stdin = stdin.map(|f| c.dir.join(f));
    let n = run(c.nej(&sub(&ngc)), stdin.as_deref());
    let i = run(c.iets(&sub(&igc)), stdin.as_deref());
    let (nn, ii) = (norm(&n), norm(&i));
    // the whole flake has no derivation at its top level
    let empty_ok = name == "flake-whole";
    if (empty_ok || !nn.is_empty())
        && n.status.code() == i.status.code()
        && nn == ii
        && e2e::ls(&ngc) == e2e::ls(&igc)
    {
        return Ok(());
    }
    Err(format!(
        "{name}: exit nej={:?} iets={:?}\nnej:\n{}\niets:\n{}\nroots {:?} {:?}\n{}",
        n.status.code(),
        i.status.code(),
        nn.join("\n"),
        ii.join("\n"),
        e2e::ls(&ngc),
        e2e::ls(&igc),
        stderr(&i)
    ))
}

/// iets in two chunks against one nix-eval-jobs run.
fn chunks(c: &Ctx, name: &str, args: &[String]) -> Result<(), String> {
    let n = run(c.nej(args), None);
    let mut ii = Vec::new();
    let mut code = None;
    for chunk in ["0", "1"] {
        let mut a: Vec<String> = ["--chunks", "2", "--chunk", chunk]
            .map(String::from)
            .to_vec();
        a.extend_from_slice(args);
        let i = run(c.iets(&a), None);
        ii.extend(norm(&i));
        code = i.status.code();
        if code != Some(0) {
            break;
        }
    }
    ii.sort();
    let nn = norm(&n);
    match n.status.code() == code && nn == ii {
        true => Ok(()),
        false => Err(format!(
            "{name}:\nnej:\n{}\niets:\n{}",
            nn.join("\n"),
            ii.join("\n")
        )),
    }
}

fn expect_fail(c: &Ctx, name: &str, args: &[String]) -> Result<(), String> {
    let n = run(c.nej(args), None).status;
    let i = run(c.iets(args), None).status;
    match !n.success() && !i.success() {
        true => Ok(()),
        false => Err(format!("{name}: exit nej={n} iets={i}, both should fail")),
    }
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[test]
fn registers_rewritten_aggregate() {
    let Some(c) = setup() else { return };
    let args = args(&[
        "--constituents",
        "--select",
        "j: { success = { inherit (j.success) anotherone indirect_aggregate recurseForDerivations; }; }",
        "aggregates.nix",
    ]);
    let rows = ok(&mut c.iets(&args));
    let aggregate = serde_json::Deserializer::from_slice(&rows.stdout)
        .into_iter::<Value>()
        .map(Result::unwrap)
        .find(|job| job["attr"] == "success.indirect_aggregate")
        .unwrap();
    let path = aggregate["drvPath"].as_str().unwrap();
    let bytes = fs::read(path).unwrap();
    let references = || c.s.nix_store(&["-q", "--references", path]);
    let registered = references();

    // Recreate the same path independently in the same logical store.
    c.s.nix_store(&["--delete", path]);
    ok(&mut c.nej(&args));
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(references(), registered);
}

#[test]
fn flags_match_nix_eval_jobs() {
    let Some(c) = setup() else { return };
    let alt_lock = c.s.dir().join("alt.lock");
    fs::copy(c.dir.join("flake/flake.lock"), &alt_lock).unwrap();
    let alt_lock = alt_lock.to_str().unwrap();
    let apply = r#"drv: { the-name = drv.name; version = drv.version or null; outs = drv.outputs or [ "out" ]; }"#;
    let impure = r#"{ x = derivation { name = "x-${builtins.currentSystem}"; system = builtins.currentSystem; builder = ":"; }; }"#;
    let checks: &[(&str, &[&str], Option<&str>)] = &[
        ("basic", &["ci.nix"], None),
        ("meta", &["--meta", "ci.nix"], None),
        (
            "force-recurse",
            &["--meta", "--force-recurse", "ci.nix"],
            None,
        ),
        (
            "no-instantiate",
            &[
                "--meta",
                "--no-instantiate",
                "--gc-roots-dir",
                "GCROOTS",
                "ci.nix",
            ],
            None,
        ),
        ("input-drvs", &["--show-input-drvs", "ci.nix"], None),
        (
            "gc-roots",
            &["--gc-roots-dir", "GCROOTS", "--meta", "ci.nix"],
            None,
        ),
        ("apply", &["--apply", apply, "ci.nix"], None),
        ("apply-error", &["--apply", "drv: drv.name", "ci.nix"], None),
        (
            "select",
            &[
                "--select",
                "jobs: { inherit (jobs) builtJob recurse; }",
                "--meta",
                "ci.nix",
            ],
            None,
        ),
        (
            "expr",
            &[
                "--expr",
                r#"import ./ci.nix { system = "aarch64-linux"; }"#,
                "--meta",
            ],
            None,
        ),
        (
            "expr-E",
            &["-E", "(import ./ci.nix { }).recurse", "--meta"],
            None,
        ),
        (
            "argstr",
            &["--argstr", "system", "aarch64-linux", "ci.nix"],
            None,
        ),
        (
            "arg",
            &["--arg", "system", r#""i686-linux""#, "ci.nix"],
            None,
        ),
        (
            "arg-from-file",
            &["--arg-from-file", "system", "system.txt", "ci.nix"],
            None,
        ),
        (
            "arg-from-stdin",
            &["--arg-from-stdin", "system", "ci.nix"],
            Some("system.txt"),
        ),
        (
            "option",
            &[
                "--option",
                "allow-import-from-derivation",
                "false",
                "--show-trace",
                "--quiet",
                "--max-jobs",
                "1",
                "--log-format",
                "raw",
                "ci.nix",
            ],
            None,
        ),
        ("verbose", &["--verbose", "--debug", "ci.nix"], None),
        (
            "log-format-json",
            &["--log-format", "internal-json", "--show-trace", "ci.nix"],
            None,
        ),
        ("impure", &["--impure", "--expr", impure], None),
        (
            "flake",
            &[
                "--flake",
                "./flake#hydraJobs",
                "--meta",
                "--gc-roots-dir",
                "GCROOTS",
            ],
            None,
        ),
        ("flake-whole", &["--flake", "./flake"], None),
        (
            "flake-select",
            &[
                "--flake",
                "./flake",
                "--select",
                "flake: flake.outputs.hydraJobs",
                "--meta",
            ],
            None,
        ),
        (
            "flake-select-fragment",
            &[
                "--flake",
                "./flake#hydraJobs",
                "--select",
                "outputs: { inherit (outputs) builtJob; }",
            ],
            None,
        ),
        (
            "flake-legacy",
            &[
                "--flake",
                "./flake#legacyPackages.x86_64-linux.success",
                "--meta",
            ],
            None,
        ),
        (
            "flake-reference-lock",
            &[
                "--flake",
                "./flake#hydraJobs",
                "--reference-lock-file",
                alt_lock,
                "--meta",
            ],
            None,
        ),
        (
            "constituents",
            &[
                "--constituents",
                "--gc-roots-dir",
                "GCROOTS",
                "--meta",
                "aggregates.nix",
            ],
            None,
        ),
        (
            "constituents-flake",
            &[
                "--constituents",
                "--flake",
                "./flake#legacyPackages.x86_64-linux",
                "--meta",
            ],
            None,
        ),
        (
            "constituents-select",
            &[
                "--constituents",
                "--select",
                "j: { inherit (j) success; }",
                "aggregates.nix",
            ],
            None,
        ),
        (
            "ca",
            &[
                "--extra-experimental-features",
                "ca-derivations",
                "--no-instantiate",
                "--meta",
                "ca.nix",
            ],
            None,
        ),
        (
            "ca-workers",
            &[
                "--extra-experimental-features",
                "ca-derivations",
                "--no-instantiate",
                "--workers",
                "3",
                "ca.nix",
            ],
            None,
        ),
        (
            "cache-status-constituents",
            &[
                "--check-cache-status",
                "--constituents",
                "--gc-roots-dir",
                "GCROOTS",
                "aggregates.nix",
            ],
            None,
        ),
    ];
    let mut failed = Vec::new();
    for (name, a, stdin) in checks {
        failed.extend(check(&c, name, &args(a), *stdin).err());
    }
    if let Ok(np) = env::var("IETS_TEST_NIXPKGS") {
        let inc = format!("nixpkgs={np}");
        let hello = "{ inherit (import <nixpkgs> { }) hello; }";
        let a = args(&["--include", &inc, "--expr", hello, "--no-instantiate"]);
        failed.extend(check(&c, "include", &a, None).err());
        let a = args(&["--check-cache-status", "--meta", "-I", &inc, "cache.nix"]);
        failed.extend(check(&c, "cache-status", &a, None).err());
    }
    failed.extend(chunks(&c, "chunks", &args(&["--meta", "ci.nix"])).err());
    let fails: &[(&str, &[&str])] = &[
        (
            "no-instantiate-constituents",
            &["--no-instantiate", "--constituents", "aggregates.nix"],
        ),
        (
            "no-instantiate-cache",
            &["--no-instantiate", "--check-cache-status", "ci.nix"],
        ),
        (
            "no-instantiate-input-drvs",
            &["--no-instantiate", "--show-input-drvs", "ci.nix"],
        ),
        ("select-not-attrs", &["--select", r#"x: "str""#, "ci.nix"]),
        ("no-expr", &[]),
    ];
    for (name, a) in fails {
        failed.extend(expect_fail(&c, name, &args(a)).err());
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}

/// Every internal-json record of one run carries one `sid`, and
/// IETS_SESSION_ID sets it (docs/reference/errors.md).
#[rstest]
fn one_session_id_per_run(bin: Iets) {
    let e = r#"{ a = builtins.trace "a" (derivation { name = "a"; system = "x"; builder = ":"; }); b = builtins.trace "b" (derivation { name = "b"; system = "x"; builder = ":"; }); }"#;
    let sids = |id: Option<&str>| -> Vec<String> {
        let mut c = bin.cmd();
        if let Some(id) = id {
            c.env("IETS_SESSION_ID", id);
        }
        c.args(["eval-jobs", "--workers", "2", "--no-instantiate"])
            .args(["--log-format", "internal-json", "--expr", e]);
        let o = c.output().unwrap();
        stderr(&o)
            .lines()
            .filter_map(|l| l.strip_prefix("@nix "))
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap();
                v["sid"].as_str().unwrap_or_default().to_string()
            })
            .collect()
    };
    let own = sids(None);
    assert_eq!(own.len(), 3, "{own:?}");
    assert!(own.iter().all(|s| *s == own[0]), "{own:?}");
    assert_eq!(own[0].as_bytes()[14], b'7', "a UUIDv7: {}", own[0]);
    assert!(sids(Some("run-42")).iter().all(|s| s == "run-42"));
}

fn ci(bin: &Iets) -> Command {
    let mut c = bin.cmd();
    c.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/evaljobs"))
        .args(["eval-jobs", "--workers", "2", "--no-instantiate"]);
    c
}

#[rstest]
#[case::walk("0")]
#[case::collector("1024")]
fn job_paths_require_utf8(bin: Iets, #[case] memory: &str) {
    let run = |name| {
        ci(&bin)
            .args(["--max-memory-size", memory, "--arg", "name", name, "--expr"])
            .arg(r#"{ name }: let job = derivation { name = "job"; system = "x"; builder = ":"; }; in { a = job; ${name} = job; }"#)
            .output()
            .unwrap()
    };
    let invalid = run(r#"builtins.substring 0 1 "é""#);
    assert!(!invalid.status.success());
    let error = stderr(&invalid);
    assert!(error.contains("invalid UTF-8"), "{error}");
    assert!(invalid.stdout.is_empty());

    let valid = run(r#""<non-utf8>""#);
    assert!(valid.status.success(), "{}", stderr(&valid));
    assert!(
        norm(&valid)
            .iter()
            .any(|line| line.contains(r#""attrPath":["<non-utf8>"]"#))
    );
}

/// A shell process substitution names a pipe, which can be read only once.
#[cfg(target_os = "linux")]
#[rstest]
fn the_collector_does_not_drain_file_arguments(bin: Iets) {
    let (read, mut write) = io::pipe().unwrap();
    write.write_all(b"aarch64-linux").unwrap();
    drop(write);
    let path = format!("/proc/self/fd/{}", read.as_raw_fd());
    let mut c = bin.cmd();
    c.args([
        "eval-jobs",
        "--workers",
        "1",
        "--no-instantiate",
        "--arg-from-file",
        "system",
        &path,
        "--max-memory-size",
        "4096",
        "--expr",
        r#"{ system }: { job = derivation { inherit system; name = "job"; builder = ":"; }; }"#,
    ]);
    // Only the child inherits the descriptor, as with Bash's <(printf ...).
    // fcntl is async-signal-safe between fork and exec.
    unsafe {
        c.pre_exec(move || {
            rustix::io::fcntl_setfd(&read, rustix::io::FdFlags::empty()).map_err(Into::into)
        });
    }
    let row: Value = serde_json::from_slice(&ok(&mut c).stdout).unwrap();
    assert_eq!(row["system"], "aarch64-linux");
}

#[rstest]
#[case::walk("0")]
#[case::collector("1024")]
fn job_argument_bytes(bin: Iets, #[case] memory: &str) {
    let expr = r#"{ x }: { job = derivation { name = builtins.hashString "sha256" x; system = "x"; builder = ":"; }; }"#;
    let run = |cmd: &mut Command, value: &[u8]| {
        let out = ok(cmd.args(["--max-memory-size", memory, "--expr", expr]));
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        let expected = hash_bytes(HashAlgo::Sha256, value).to_base16();
        assert_eq!(row["name"], expected);
    };
    let mixed = b"a\xf4\x8f\xbe\x80\xff\xf4\x8f\xbf\xbfb";
    for value in [b"".as_slice(), b"ordinary", mixed] {
        run(
            ci(&bin)
                .args(["--argstr", "x"])
                .arg(OsStr::from_bytes(value)),
            value,
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input-\u{10ff80}");
    fs::write(&path, mixed).unwrap();
    run(ci(&bin).args(["--arg-from-file", "x"]).arg(&path), mixed);
    run(
        ci(&bin)
            .args(["--arg-from-stdin", "x"])
            .stdin(File::open(path).unwrap()),
        mixed,
    );
}

#[rstest]
#[case::walk("0")]
#[case::collector("4096")]
fn only_the_last_auto_argument_supplies_a_value(bin: Iets, #[case] memory: &str) {
    let dir = tempfile::tempdir().unwrap();
    let expr = r#"{ label, system }: { job = derivation { system = "test-" + system; name = label; builder = ":"; }; }"#;
    let job = || {
        let mut c = ci(&bin);
        c.current_dir(dir.path())
            .args(["--max-memory-size", memory, "--expr", expr]);
        c
    };
    fs::write(dir.path().join("input"), "from-stdin").unwrap();
    let out = ok(job()
        .args(["--argstr", "other", "--arg-from-file"])
        .args(["--arg-from-file", "label", "missing"])
        .args(["--arg", "label", r#""final""#])
        .args(["--arg-from-stdin", "system", "--arg-from-stdin", "system"])
        .stdin(File::open(dir.path().join("input")).unwrap()));
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["name"], "final");
    assert_eq!(row["system"], "test-from-stdin");

    let distinct = ok(job()
        .args(["--arg-from-stdin", "system", "--arg-from-stdin", "label"])
        .stdin(File::open(dir.path().join("input")).unwrap()));
    let row: Value = serde_json::from_slice(&distinct.stdout).unwrap();
    assert_eq!(row["name"], "from-stdin");
    assert_eq!(row["system"], "test-");

    let missing = job()
        .args(["--argstr", "label", "initial"])
        .args(["--arg-from-file", "label", "missing"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("cannot read 'missing'"));
}

#[rstest]
#[case::walk("0")]
#[case::collector("4096")]
fn winning_files_and_expressions_report_errors_in_name_order(bin: Iets, #[case] memory: &str) {
    let dir = tempfile::tempdir().unwrap();
    for (file_name, expr_name, file_first) in [("z", "a", false), ("a", "z", true)] {
        let out = ci(&bin)
            .current_dir(dir.path())
            .args([
                "--max-memory-size",
                memory,
                "--expr",
                "{}",
                "--arg-from-file",
                file_name,
                "missing",
                "--arg",
                expr_name,
                "(",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let err = stderr(&out);
        assert_eq!(err.contains("cannot read 'missing'"), file_first, "{err}");
        if !file_first {
            assert!(
                err.contains("syntax") || err.contains("unexpected"),
                "{err}"
            );
        }
    }
}

/// Hydra passes a file jobset as `<input/path>`.
#[rstest]
#[case::walk("0")]
#[case::collector("4096")]
fn a_lookup_path_operand_goes_through_the_search_path(bin: Iets, #[case] memory: &str) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("default.nix"),
        r#"{ job = derivation { name = "job"; system = "x"; builder = ":"; }; }"#,
    )
    .unwrap();
    let out = ok(ci(&bin)
        .args(["--max-memory-size", memory, "--impure", "-I"])
        .arg(format!("src={}", dir.path().display()))
        .arg("<src/default.nix>"));
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["name"], "job");
}

#[rstest]
fn worker_keeps_flag_shaped_include_operand(bin: Iets) {
    let system = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/evaljobs/system.txt");
    let output = ok(ci(&bin).stdin(File::open(system).unwrap()).args([
        "--max-memory-size",
        "1024",
        "--include",
        "--arg-from-stdin",
        "--arg-from-stdin",
        "system",
        "--expr",
        r#"{ system }: { job = derivation { inherit system; name = "job"; builder = ":"; }; }"#,
    ]));
    let row: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(row["system"], "aarch64-linux");
}

/// Every line from a worker carries the `stats` nixbot reads.
#[rstest]
fn every_line_has_stats(bin: Iets) {
    let o = ok(ci(&bin).arg("ci.nix"));
    let lines: Vec<Value> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!lines.is_empty());
    for l in &lines {
        assert!(
            l["stats"]["wallMs"].is_u64() && l["stats"]["allocBytes"].is_u64(),
            "{l}"
        );
    }
    assert!(
        lines
            .iter()
            .any(|l| l["stats"]["allocBytes"].as_u64() > Some(0))
    );
}

/// A write that fails (here a full disk) fails the run: the output is not
/// the whole job set. With worker processes and in one process.
#[cfg(target_os = "linux")]
#[rstest]
fn a_failed_write_fails_the_run(bin: Iets, #[values("4096", "0")] max_memory: &str) {
    assert_write_failure(ci(&bin).args(["--max-memory-size", max_memory, "ci.nix"]));
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_write_of_a_withheld_aggregate_fails_the_run() {
    let Some(store) = Store::start_with(&[]) else {
        return;
    };
    // This named aggregate is the only result. It is written during finish.
    assert_write_failure(
        store
            .iets()
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/evaljobs"))
            .args([
                "eval-jobs",
                "--impure",
                "--constituents",
                "--select",
                "j: { inherit (j.failures) missingOnly; }",
                "aggregates.nix",
            ]),
    );
}

#[cfg(target_os = "linux")]
fn assert_write_failure(command: &mut Command) {
    let full = File::options().write(true).open("/dev/full").unwrap();
    let o = command.stdout(full).output().unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("error: cannot write to stdout: No space left on device"),
        "{}",
        stderr(&o)
    );
}

/// `--verbose` and `--debug` are one warning each, from the main process;
/// `--max-jobs` and `--quiet` hold (docs/reference/divergences.md).
#[rstest]
fn ignored_flags_warn_once(bin: Iets) {
    let o = ci(&bin)
        .args([
            "--verbose",
            "--debug",
            "--verbose",
            "--max-jobs",
            "1",
            "--quiet",
            "ci.nix",
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let warned: Vec<String> = stderr(&o)
        .lines()
        .filter(|l| l.starts_with("warning: "))
        .map(String::from)
        .collect();
    let want: Vec<String> = ["--verbose", "--debug"]
        .iter()
        .map(|f| {
            format!("warning: '{f}' is ignored: iets has one log level, the one Nix starts at")
        })
        .collect();
    assert_eq!(warned, want);
}

/// `accept-flake-config` waits for a flake with a `nixConfig`, as nixbot
/// passes it to every project. Only the workers evaluate the flake, so they
/// tell the collector, and the warning comes once for all of them. Without
/// a `nixConfig` it is none: Nix does nothing with the setting either.
#[test]
fn accept_flake_config_waits_for_a_nix_config() {
    let Some(s) = Store::start_with(&[]) else {
        return;
    };
    let warnings = |name: &str, nix_config: &str| -> usize {
        let dir = s.dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        let flake = format!(
            "{{\n  {nix_config}\n  outputs = {{ self }}: {{\n    hydraJobs = {{\n      a = derivation {{ name = \"a\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; }};\n      b = derivation {{ name = \"b\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; }};\n    }};\n  }};\n}}\n"
        );
        fs::write(dir.join("flake.nix"), flake).unwrap();
        fs::write(
            dir.join("flake.lock"),
            r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
        )
        .unwrap();
        let target = format!("{}#hydraJobs", dir.display());
        let o = ok(s.iets().args([
            "eval-jobs",
            "--workers",
            "2",
            "--no-instantiate",
            "--option",
            "accept-flake-config",
            "true",
            "--flake",
            target.as_str(),
        ]));
        stderr(&o)
            .lines()
            .filter(|l| l.starts_with("warning: setting 'accept-flake-config' is ignored:"))
            .count()
    };
    assert_eq!(warnings("plain", ""), 0);
    let nc = "nixConfig.extra-substituters = [ \"https://cache.invalid\" ];";
    assert_eq!(warnings("nc", nc), 1);
}

/// `--iets-option` leaves the argv before any command sees it, so the
/// collector puts it back for every worker. Only a worker that read
/// `cache-dir` makes the directory.
#[rstest]
fn iets_options_reach_the_workers(bin: Iets) {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("opt-cache");
    let mut c = bin.cmd();
    c.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/evaljobs"))
        .args(["eval-jobs", "--iets-option", "cache-dir"])
        .arg(&cache)
        .args(["--workers", "2", "--no-instantiate", "ci.nix"]);
    ok(&mut c);
    assert!(cache.exists());
}

#[rstest]
fn worker_requests_only_admitted_children_at_the_chunk_depth(bin: Iets) {
    let input = tempfile::NamedTempFile::new().unwrap();
    fs::write(input.path(), "do []\nexit\n").unwrap();
    let expr = r#"{ c = throw "unused"; b = null; M = null; a = null; }"#;
    for (chunk, depth, names) in [
        ("0", "1", vec!["M", "a", "c"]),
        ("1", "1", vec!["b"]),
        ("0", "2", vec!["M", "a", "b", "c"]),
    ] {
        let output = ok(ci(&bin)
            .args([
                "--worker",
                "--chunks",
                "2",
                "--chunk",
                chunk,
                "--chunk-depth",
                depth,
                "--expr",
                expr,
            ])
            .stdin(File::open(input.path()).unwrap()));
        let text = str::from_utf8(&output.stdout).unwrap();
        let response: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(response["attrs"], serde_json::json!(names));
    }
}

#[rstest]
fn dump_drvs_and_sources_work_in_single_and_worker_modes(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("hello.txt"), "hello world\n").unwrap();
    fs::create_dir_all(work.path().join("pkg")).unwrap();
    fs::write(work.path().join("pkg/keep.txt"), "keep\n").unwrap();
    fs::write(work.path().join("pkg/drop.txt"), "drop\n").unwrap();
    let expr = r#"
let
  base = derivation {
    name = "base";
    system = "x86_64-linux";
    builder = "/bin/sh";
    src = "${./hello.txt}";
  };
  filtered = builtins.path {
    path = ./pkg;
    name = "filtered-pkg";
    filter = path: _type: builtins.baseNameOf path != "drop.txt";
  };
  note = builtins.toFile "note.txt" "uses ${./hello.txt}";
in {
  app = derivation {
    name = "app";
    system = "x86_64-linux";
    builder = "/bin/sh";
    inherit base filtered note;
  };
}
"#;
    fs::write(work.path().join("jobs.nix"), expr).unwrap();

    let run = |name: &str, max_mem: &str| {
        let drvs = work.path().join(format!("drvs-{name}"));
        let sources = work.path().join(format!("sources-{name}.json"));
        let mut c = bin.cmd();
        c.current_dir(work.path())
            .args([
                "eval-jobs",
                "--no-instantiate",
                "--workers",
                "2",
                "--max-memory-size",
                max_mem,
                "--dump-drvs",
            ])
            .arg(&drvs)
            .arg("--dump-sources")
            .arg(&sources)
            .arg("jobs.nix");
        let out = ok(&mut c);
        let jobs: Vec<Value> = str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["attr"], "app");
        assert!(jobs[0]["error"].is_null(), "job errored: {}", jobs[0]);
        let drvs: BTreeMap<String, String> = fs::read_dir(&drvs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    fs::read_to_string(&p).unwrap(),
                )
            })
            .collect();
        (drvs, fs::read(&sources).unwrap())
    };

    let single = run("single", "0");
    assert_eq!(single, run("worker", "4096"));
    let (drvs, manifest) = single;
    // app.drv and its dependency base.drv, as ATerms
    let mut names: Vec<&str> = drvs.keys().map(|n| n.split_once('-').unwrap().1).collect();
    names.sort_unstable();
    assert_eq!(names, ["app.drv", "base.drv"]);
    assert!(drvs.values().all(|t| t.starts_with("Derive(")), "{drvs:?}");
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    let has = |want: &dyn Fn(&Value) -> bool| manifest.as_object().unwrap().values().any(want);
    let fs_source = |v: &Value| v["kind"] == "source" && v["origin"]["type"] == "fs";
    let keep = work.path().join("pkg/keep.txt").display().to_string();
    assert!(
        has(&|v| fs_source(v) && v["origin"]["accepted"].is_null()),
        "missing plain fs source in {manifest}"
    );
    assert!(
        has(&|v| fs_source(v) && v["origin"]["accepted"] == serde_json::json!([keep])),
        "missing filtered fs source in {manifest}"
    );
    assert!(
        has(&|v| v["kind"] == "text"
            && v["origin"]["type"] == "mem"
            && !v["references"].as_array().unwrap().is_empty()),
        "missing toFile text source in {manifest}"
    );
}

#[rstest]
fn dump_drvs_and_sources_handle_empty_jobsets(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let drvs = work.path().join("empty-drvs");
    let sources = work.path().join("empty-sources.json");
    let mut c = bin.cmd();
    c.current_dir(work.path())
        .args(["eval-jobs", "--no-instantiate", "--dump-drvs"])
        .arg(&drvs)
        .arg("--dump-sources")
        .arg(&sources)
        .args(["--expr", "{}"]);
    ok(&mut c);
    assert!(drvs.is_dir());
    assert_eq!(fs::read_dir(&drvs).unwrap().count(), 0);
    assert_eq!(fs::read_to_string(&sources).unwrap().trim(), "{}");
}
