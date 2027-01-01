//! nix-eval-jobs and `iets eval-jobs` with every supported flag combination
//! on the jobsets in tests/evaljobs. The outputs are compared per line, with
//! keys sorted, error text replaced by `true` and timings dropped.
//!
//! Needs `IETS_TEST_NIX_EVAL_JOBS`. The cases that import nixpkgs also need
//! `IETS_TEST_NIXPKGS`.
#![cfg(unix)]

use iets_e2e::{e2e, hermetic};

use hermetic::{Iets, bin};
use rstest::rstest;

use iets_store::hash::{HashAlgo, hash_bytes};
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

use e2e::{Store, ok, stderr, stdout};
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
    copy_dir(&iets_e2e::root().join("tests/evaljobs"), &dir);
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
    c.current_dir(iets_e2e::root().join("tests/evaljobs"))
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

/// The key holds an argument file's bytes, whichever process evaluates, so
/// new contents are a miss and the same contents a hit.
#[rstest]
#[case::walk("0")]
#[case::collector("1024")]
fn file_argument_contents_key_the_cache(bin: Iets, #[case] memory: &str) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tag");
    let run = |tag: &str| {
        fs::write(&file, tag).unwrap();
        let mut c = ci(&bin);
        c.args([
            "--timings",
            "--max-memory-size",
            memory,
            "--arg-from-file",
            "tag",
        ])
        .arg(&file)
        .args([
            "--expr",
            r#"{ tag }: { job = derivation { name = tag; system = "x"; builder = ":"; }; }"#,
        ]);
        let out = ok(&mut c);
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        (row["name"].as_str().unwrap().to_string(), stderr(&out))
    };
    assert_eq!(run("v1").0, "v1");
    let (name, err) = run("v2");
    assert_eq!(name, "v2", "{err}");
    assert!(!err.contains("cache: hit,"), "{err}");
    let (name, err) = run("v2");
    assert_eq!(name, "v2", "{err}");
    assert!(err.contains("cache: hit,"), "{err}");
}

#[rstest]
#[case::walk("0")]
#[case::collector("1024")]
fn job_argument_bytes(bin: Iets, #[case] memory: &str) {
    let expr = r#"{ x }: { job = derivation { name = builtins.hashString "sha256" x; system = "x"; builder = ":"; }; }"#;
    let run = |cmd: &mut Command, value: &[u8]| {
        // a hit on the `--argstr` run's entry would leave the workers unread
        cmd.arg("--no-tracing-cache");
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
    let system = iets_e2e::root().join("tests/evaljobs/system.txt");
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
            .current_dir(iets_e2e::root().join("tests/evaljobs"))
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
    c.current_dir(iets_e2e::root().join("tests/evaljobs"))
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

/// A derivation named `name`, which may interpolate.
fn drv(name: &str) -> String {
    format!(r#"derivation {{ name = "{name}"; system = "x86_64-linux"; builder = "/bin/sh"; }}"#)
}

#[rstest]
#[case::single("0")]
#[case::collector("4096")]
fn tracing_cache_hits_and_invalidates_across_modes(bin: Iets, #[case] max_memory: &str) {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let jobset = dir.path().join("jobs.nix");
    let write_jobs = |ver: &str| {
        let (a, b) = (drv(&format!("a-{ver}")), drv(&format!("b-{ver}")));
        fs::write(&jobset, format!("{{ a = {a}; b = {b}; }}")).unwrap();
    };
    write_jobs("v1");

    let run = |extra: &[&str]| {
        let mut c = bin.cmd();
        c.args([
            "eval-jobs",
            "--no-instantiate",
            "--timings",
            "--workers",
            "2",
            "--max-memory-size",
            max_memory,
            "--cache-dir",
        ])
        .arg(&cache)
        .args(extra)
        .arg(&jobset);
        ok(&mut c)
    };

    let first = run(&[]);
    let first_err = stderr(&first);
    assert!(first_err.contains("cache: wrote "), "{first_err}");
    assert!(stdout(&first).contains("a-v1"));

    let second = run(&[]);
    let second_err = stderr(&second);
    assert!(second_err.contains("cache: hit,"), "{second_err}");
    if max_memory != "0" {
        assert!(
            second_err.contains("0 worker processes spawned"),
            "{second_err}"
        );
    }
    assert_eq!(norm(&first), norm(&second));

    // --no-tracing-cache skips the cache entry.
    let nocache = run(&["--no-tracing-cache"]);
    let nocache_err = stderr(&nocache);
    assert!(!nocache_err.contains("cache: hit,"), "{nocache_err}");

    // Modifying the evaluated file invalidates the entry.
    write_jobs("v2");
    let third = run(&[]);
    let third_err = stderr(&third);
    assert!(third_err.contains("cache: miss ("), "{third_err}");
    assert!(stdout(&third).contains("a-v2"));
}

#[rstest]
fn tracing_cache_isolates_chunks(bin: Iets) {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let a_file = dir.path().join("a.nix");
    let b_file = dir.path().join("b.nix");
    let root = dir.path().join("jobs.nix");
    fs::write(&a_file, drv("alpha-v1")).unwrap();
    fs::write(&b_file, drv("beta-v1")).unwrap();
    fs::write(&root, "{ a = import ./a.nix; b = import ./b.nix; }\n").unwrap();

    // FNV-1a (`jobs::fnv_step`) puts `a` in chunk 0 and `b` in chunk 1.
    let run_chunk = |chunk: &str| {
        let mut c = bin.cmd();
        c.args([
            "eval-jobs",
            "--no-instantiate",
            "--timings",
            "--workers",
            "1",
            "--chunks",
            "2",
            "--chunk",
            chunk,
            "--chunk-depth",
            "1",
            "--cache-dir",
        ])
        .arg(&cache)
        .arg(&root);
        ok(&mut c)
    };
    assert!(stdout(&run_chunk("0")).contains("alpha-v1"));
    assert!(stdout(&run_chunk("1")).contains("beta-v1"));

    // Edit only b.nix: a's chunk stays cached, b's chunk invalidates.
    fs::write(&b_file, drv("beta-v2")).unwrap();
    let a_again = run_chunk("0");
    let a_err = stderr(&a_again);
    assert!(a_err.contains("cache: hit,"), "{a_err}");
    assert!(a_err.contains("0 worker processes spawned"), "{a_err}");

    let b_again = run_chunk("1");
    let b_err = stderr(&b_again);
    assert!(b_err.contains("cache: miss ("), "{b_err}");
    assert!(stdout(&b_again).contains("beta-v2"));
}

/// Workers hash an environment read with the cache store's key, as the
/// collector that validates the merged entry does.
#[rstest]
fn tracing_cache_hits_on_env_reads_in_worker_pool(bin: Iets) {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let jobset = dir.path().join("jobs.nix");
    let a = drv(r#"a-${builtins.getEnv "IETS_JOB_TAG"}"#);
    fs::write(&jobset, format!("{{ a = {a}; }}")).unwrap();
    let run = |tag: &str| {
        let mut c = bin.cmd();
        c.env("IETS_JOB_TAG", tag)
            .args([
                "eval-jobs",
                "--impure",
                "--no-instantiate",
                "--timings",
                "--workers",
                "1",
                "--max-memory-size",
                "4096",
                "--cache-dir",
            ])
            .arg(&cache)
            .arg(&jobset);
        ok(&mut c)
    };

    let first_err = stderr(&run("v1"));
    assert!(first_err.contains("cache: wrote "), "{first_err}");
    let second = run("v1");
    let second_err = stderr(&second);
    assert!(second_err.contains("cache: hit,"), "{second_err}");
    assert!(stdout(&second).contains("a-v1"));
    let third = run("v2");
    let third_err = stderr(&third);
    assert!(third_err.contains("cache: miss ("), "{third_err}");
    assert!(stdout(&third).contains("a-v2"));
}

/// `--dump-drvs` writes on a miss and replays from the tracing cache into a
/// new directory, with no daemon, in both process modes; an entry without
/// tables does not serve it.
#[rstest]
fn dump_drvs_replays_from_the_tracing_cache(bin: Iets) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/hello.txt"), "hello-source\n").unwrap();
    let jobset = dir.path().join("jobs.nix");
    let a = r#"derivation {
    name = "dump-a";
    system = "x86_64-linux";
    builder = "/bin/sh";
    src = ./src;
    note = builtins.toFile "note.txt" "inline-text";
  }"#;
    fs::write(&jobset, format!("{{ a = {a}; b = {}; }}", drv("dump-b"))).unwrap();
    let files = |d: &Path| -> Vec<(String, Vec<u8>)> {
        let names = e2e::ls(d);
        names
            .into_iter()
            .map(|n| (n.clone(), fs::read(d.join(n)).unwrap()))
            .collect()
    };
    let eval_jobs = |cache: &Path, max_mem: &str, dump: Option<&Path>| {
        let mut c = bin.cmd();
        c.env("NIX_DAEMON_SOCKET_PATH", "/nonexistent/iets-no-daemon")
            .args([
                "eval-jobs",
                "--no-instantiate",
                "--timings",
                "--workers",
                "1",
            ])
            .args(["--max-memory-size", max_mem, "--cache-dir"])
            .arg(cache);
        if let Some(dir) = dump {
            c.arg("--dump-drvs").arg(dir);
        }
        ok(c.arg(&jobset))
    };

    // a directory name that is not UTF-8 where the file system takes one
    let raw = match fs::create_dir(dir.path().join(OsStr::from_bytes(b"probe-\x80"))) {
        Ok(()) => true,
        // Some filesystems require UTF-8 names.
        Err(e) => {
            assert_eq!(e.raw_os_error(), Some(libc::EILSEQ), "{e}");
            false
        }
    };
    for max_mem in ["0", "64"] {
        let at = |name: &str| dir.path().join(format!("{max_mem}-{name}"));
        let cache = at("cache");
        let dump = |n: &str| {
            // a hit dumps where a run does
            let mut drvs = at(&format!("drvs{n}-")).into_os_string();
            drvs.push(OsStr::from_bytes(if raw { b"\x80" } else { b"x" }));
            PathBuf::from(drvs)
        };
        // an entry without tables, under the same flags otherwise
        eval_jobs(&cache, max_mem, None);
        let (d1, d2) = (dump("1"), dump("2"));
        let first = eval_jobs(&cache, max_mem, Some(&d1));
        let first_err = stderr(&first);
        assert!(first_err.contains("cache: wrote "), "{first_err}");
        let drvs = files(&d1);
        assert_eq!(drvs.len(), 2, "{max_mem}: {drvs:?}");
        let second = eval_jobs(&cache, max_mem, Some(&d2));
        let second_err = stderr(&second);
        assert!(second_err.contains("cache: hit,"), "{second_err}");
        if max_mem != "0" {
            assert!(
                second_err.contains("0 worker processes spawned"),
                "{second_err}"
            );
        }
        assert_eq!(norm(&second), norm(&first));
        assert_eq!(files(&d2), drvs);
    }
}

/// The collector's temporary paths and an argument file's path reach the
/// workers byte for byte, so a `$TMPDIR` and a file name that are not UTF-8
/// still hand over the snapshot and the traces an entry is made from.
#[rstest]
fn worker_paths_keep_every_byte(bin: Iets) {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join(OsStr::from_bytes(b"tmp-\xff"));
    if let Err(e) = fs::create_dir(&tmp) {
        // Some filesystems require UTF-8 names.
        assert_eq!(e.raw_os_error(), Some(libc::EILSEQ), "{e}");
        return;
    }
    let arg = dir.path().join(OsStr::from_bytes(b"tag-\xfe.txt"));
    fs::write(&arg, "v1").unwrap();
    let jobset = dir.path().join("jobs.nix");
    fs::write(
        &jobset,
        format!("{{ tag }}: {{ a = {}; }}", drv("a-${tag}")),
    )
    .unwrap();
    let run = || {
        let mut c = bin.cmd();
        c.env("TMPDIR", &tmp)
            .args([
                "eval-jobs",
                "--no-instantiate",
                "--timings",
                "--workers",
                "1",
            ])
            .args(["--max-memory-size", "4096", "--cache-dir"])
            .arg(dir.path().join("cache"))
            .args(["--arg-from-file", "tag"])
            .arg(&arg)
            .arg(&jobset);
        ok(&mut c)
    };
    let first = run();
    let first_err = stderr(&first);
    assert!(stdout(&first).contains("a-v1"), "{first_err}");
    assert!(first_err.contains("cache: wrote "), "{first_err}");
    let second_err = stderr(&run());
    assert!(second_err.contains("cache: hit,"), "{second_err}");
}

/// Without a daemon, in one process and in a worker pool.
#[rstest]
fn dump_drvs_writes_the_closure_of_each_job(bin: Iets, #[values("0", "4096")] max_memory: &str) {
    let work = tempfile::tempdir().unwrap();
    let dump = |dir: &str, expr: &str| {
        let dir = work.path().join(dir);
        let mut c = bin.cmd();
        c.args(["eval-jobs", "--no-instantiate", "--workers", "2"])
            .args(["--max-memory-size", max_memory, "--dump-drvs"])
            .arg(&dir)
            .args(["--expr", expr]);
        ok(&mut c);
        let mut names: Vec<String> = (fs::read_dir(&dir).unwrap())
            .map(|e| {
                let path = e.unwrap().path();
                assert!(fs::read(&path).unwrap().starts_with(b"Derive("));
                let name = path.file_name().unwrap().to_str().unwrap();
                name.split_once('-').unwrap().1.to_owned()
            })
            .collect();
        names.sort_unstable();
        names
    };
    let jobs = r#"
      let drv = name: dep: derivation {
        inherit name dep;
        system = "x86_64-linux";
        builder = "/bin/sh";
      };
      in { a = drv "a" (drv "base" null); b = drv "b" null; }"#;
    assert_eq!(dump("jobs", jobs), ["a.drv", "b.drv", "base.drv"]);
    assert!(dump("empty", "{ }").is_empty());
}

/// nixbot evaluates a detached worktree as `git+file://WT?rev=SHA&submodules=1`
/// after `git submodule update --init`. Each submodule is the commit that the
/// revision names, read from the Git directory beside the worktree's, however
/// the checkout has moved on, and a commit that is not there is not fetched.
#[rstest]
fn a_pinned_revision_reads_its_submodules_from_the_repository(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let at = |rel: &str| work.path().join(rel);
    let write = |rel: &str, text: &str| {
        fs::create_dir_all(at(rel).parent().unwrap()).unwrap();
        fs::write(at(rel), text).unwrap();
    };
    let commit = |dir: &str, msg: &str| {
        e2e::git(&at(dir), &["add", "-A"]);
        e2e::git(&at(dir), &["commit", "-qm", msg]);
        e2e::stdout(&e2e::git(&at(dir), &["rev-parse", "HEAD"]))
    };
    let local = ["-c", "protocol.file.allow=always"];

    write("dep/data", "first");
    e2e::git(&at("dep"), &["init", "-q"]);
    let first = commit("dep", "first");
    write("dep/data", "second");
    let second = commit("dep", "second");

    let flake = r#"{
  outputs = { self }: {
    checks.x86_64-linux.sub = derivation {
      name = "sub-" + builtins.readFile ./sub/data;
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
  };
}"#;
    write("repo/flake.nix", flake);
    e2e::git(&at("repo"), &["init", "-q"]);
    let before = commit("repo", "before the submodule");
    let dep = at("dep");
    e2e::git(
        &at("repo"),
        &[
            local[0],
            local[1],
            "submodule",
            "add",
            "-q",
            dep.to_str().unwrap(),
            "sub",
        ],
    );
    e2e::git(&at("repo/sub"), &["checkout", "-q", &first]);
    let rev = commit("repo", "pinned to the first commit");
    // the checkout moves on: only the revision counts
    e2e::git(&at("repo/sub"), &["checkout", "-q", &second]);

    let name = |tree: &str, query: &str| {
        let out = ok(bin
            .cmd()
            .args(["eval-jobs", "--no-instantiate", "--flake"])
            .arg(format!(
                "git+file://{}?{query}#checks.x86_64-linux",
                at(tree).display()
            )));
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        row["name"].as_str().unwrap().to_owned()
    };
    let pinned = format!("rev={rev}&submodules=1");
    assert_eq!(name("repo", &pinned), "sub-first");
    assert_eq!(name("repo", "submodules=1"), "sub-second");

    // a linked worktree keeps the Git directories of its submodules in its own
    e2e::git(
        &at("repo"),
        &["worktree", "add", "-q", "--detach", "../wt", &rev],
    );
    e2e::git(
        &at("wt"),
        &[local[0], local[1], "submodule", "update", "--init", "-q"],
    );
    assert!(at("repo/.git/worktrees/wt/modules/sub").is_dir());
    assert_eq!(name("wt", &pinned), "sub-first");

    // the worktree's copy has the commit but not its tree: the main
    // checkout's whole copy is read instead
    let own = at("repo/.git/worktrees/wt/modules/sub");
    let object = e2e::git(&own, &["cat-file", "commit", &first]).stdout;
    for entry in fs::read_dir(own.join("objects")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if name == "pack" || (name.len() == 2 && name != "info") {
            fs::remove_dir_all(&path).unwrap();
        }
    }
    fs::create_dir_all(own.join("objects/pack")).unwrap();
    let file = work.path().join("commit-object");
    fs::write(&file, object).unwrap();
    let written = e2e::git(
        &own,
        &["hash-object", "-t", "commit", "-w", file.to_str().unwrap()],
    );
    assert_eq!(e2e::stdout(&written), first);
    let tree = Command::new("git")
        .arg("-C")
        .arg(&own)
        .args(["cat-file", "-e", &format!("{first}^{{tree}}")])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(!tree.success(), "the tree is still there");
    assert_eq!(name("wt", &pinned), "sub-first");

    // a `GIT_DIR` that a hook or a caller set moves no query
    let out = ok(bin
        .cmd()
        .env("GIT_DIR", ".git")
        .args(["eval-jobs", "--no-instantiate", "--flake"])
        .arg(format!(
            "git+file://{}?{pinned}#checks.x86_64-linux",
            at("repo").display()
        )));
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["name"], "sub-first");

    // a commit of the submodule that no `git submodule update` fetched
    write("dep/data", "third");
    let third = commit("dep", "third");
    let gitlink = format!("160000,{third},sub");
    e2e::git(&at("repo"), &["update-index", "--cacheinfo", &gitlink]);
    e2e::git(
        &at("repo"),
        &["commit", "-qm", "pinned to the third commit"],
    );
    let unfetched = e2e::stdout(&e2e::git(&at("repo"), &["rev-parse", "HEAD"]));
    let out = bin
        .cmd()
        .args(["eval-jobs", "--no-instantiate", "--flake"])
        .arg(format!(
            "git+file://{}?rev={unfetched}&submodules=1#checks.x86_64-linux",
            at("repo").display()
        ))
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(!out.status.success());
    assert!(
        err.contains(&format!("revision {third} of the submodule 'sub'")),
        "{err}"
    );

    // `inputs.self.lfs` reads the flake again, and its submodules still come
    // from the repository: their URL is gone
    write(
        "repo/flake.nix",
        &flake.replacen("{\n", "{\n  inputs.self.lfs = true;\n", 1),
    );
    e2e::git(&at("repo"), &["add", "flake.nix"]);
    let gitlink = format!("160000,{first},sub");
    e2e::git(&at("repo"), &["update-index", "--cacheinfo", &gitlink]);
    e2e::git(&at("repo"), &["commit", "-qm", "self lfs"]);
    let lfs = e2e::stdout(&e2e::git(&at("repo"), &["rev-parse", "HEAD"]));
    fs::remove_dir_all(at("dep")).unwrap();
    assert_eq!(
        name("repo", &format!("rev={lfs}&submodules=1")),
        "sub-first"
    );

    // a checkout from before the submodule, cleaned: its Git directory names
    // a `core.worktree` that is gone
    e2e::git(&at("repo"), &["checkout", "-q", "--detach", &before]);
    e2e::git(&at("repo"), &["clean", "-qffdx"]);
    assert!(!at("repo/sub").exists());
    assert_eq!(name("repo", &pinned), "sub-first");
}

/// A bare repository is its own Git directory, for a revision without
/// submodules as for one with them.
#[rstest]
fn a_pinned_revision_of_a_bare_repository_takes_submodules(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let repo = work.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("flake.nix"),
        r#"{
  outputs = { self }: {
    checks.x86_64-linux.plain = derivation {
      name = "plain";
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
  };
}"#,
    )
    .unwrap();
    e2e::git(&repo, &["init", "-q"]);
    e2e::git(&repo, &["add", "-A"]);
    e2e::git(&repo, &["commit", "-qm", "plain"]);
    let rev = e2e::stdout(&e2e::git(&repo, &["rev-parse", "HEAD"]));
    let bare = work.path().join("repo.git");
    e2e::git(
        work.path(),
        &["clone", "-q", "--bare", repo.to_str().unwrap(), "repo.git"],
    );
    let out = ok(bin
        .cmd()
        .args(["eval-jobs", "--no-instantiate", "--flake"])
        .arg(format!(
            "git+file://{}?rev={rev}&submodules=1#checks.x86_64-linux",
            bare.display()
        )));
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["name"], "plain");
}

/// A repository whose flake names a derivation after `expr`, with `dep` as
/// its submodule `sub`, both committed; returns the revision.
fn with_submodule(work: &Path, dep: &str, head: &str, expr: &str) -> String {
    let repo = work.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("flake.nix"),
        format!(
            r#"{{
  {head}
  outputs = {{ self }}: {{
    checks.x86_64-linux.sub = derivation {{
      name = {expr};
      system = "x86_64-linux";
      builder = "/bin/sh";
    }};
  }};
}}"#
        ),
    )
    .unwrap();
    e2e::git(&repo, &["init", "-q"]);
    let dep = work.join(dep);
    let add = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    let mut args = add.to_vec();
    args.extend([dep.to_str().unwrap(), "sub"]);
    e2e::git(&repo, &args);
    e2e::git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
            "-q",
        ],
    );
    e2e::git(&repo, &["add", "-A"]);
    e2e::git(&repo, &["commit", "-qm", "with a submodule"]);
    e2e::stdout(&e2e::git(&repo, &["rev-parse", "HEAD"]))
}

/// A new repository at `dir` with `files`, committed.
fn committed(dir: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(dir).unwrap();
    for (name, text) in files {
        fs::write(dir.join(name), text).unwrap();
    }
    e2e::git(dir, &["init", "-q"]);
    e2e::git(dir, &["add", "-A"]);
    e2e::git(dir, &["commit", "-qm", "files"]);
}

fn job_name(bin: &Iets, cache: Option<&Path>, flake: String) -> Result<String, String> {
    let mut c = bin.cmd();
    if let Some(cache) = cache {
        c.env("XDG_CACHE_HOME", cache);
    }
    let out = c
        .args(["eval-jobs", "--no-instantiate", "--flake"])
        .arg(flake)
        .output()
        .unwrap();
    if !out.status.success() {
        return Err(stderr(&out));
    }
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    Ok(row["name"].as_str().unwrap().to_owned())
}

/// A linked worktree that initialized only the outer submodule still finds
/// the inner one in the Git directories of the main checkout, which
/// initialized both.
#[rstest]
fn a_pinned_revision_finds_nested_submodules_of_the_main_checkout(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    committed(&w.join("leaf"), &[("data", "leaf")]);
    committed(&w.join("mid"), &[("readme", "mid")]);
    let leaf = w.join("leaf");
    e2e::git(
        &w.join("mid"),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            leaf.to_str().unwrap(),
            "leaf",
        ],
    );
    e2e::git(&w.join("mid"), &["commit", "-qm", "with leaf"]);
    let rev = with_submodule(
        w,
        "mid",
        "",
        r#""nested-" + builtins.readFile ./sub/leaf/data"#,
    );
    assert!(w.join("repo/.git/modules/sub/modules/leaf").is_dir());

    e2e::git(
        &w.join("repo"),
        &["worktree", "add", "-q", "--detach", "../wt", &rev],
    );
    e2e::git(
        &w.join("wt"),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "-q",
        ],
    );
    assert!(w.join("repo/.git/worktrees/wt/modules/sub").is_dir());
    assert!(
        !w.join("repo/.git/worktrees/wt/modules/sub/modules")
            .exists()
    );
    let flake = format!(
        "git+file://{}?rev={rev}&submodules=1#checks.x86_64-linux",
        w.join("wt").display()
    );
    assert_eq!(job_name(&bin, None, flake).unwrap(), "nested-leaf");
}

/// `inputs.self.lfs` smudges the files of a submodule read from the
/// repository, from the LFS objects iets has.
#[rstest]
fn a_pinned_revision_smudges_its_local_submodules(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let payload = "smudged";
    let oid = hash_bytes(HashAlgo::Sha256, payload.as_bytes()).to_base16();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
        payload.len()
    );
    committed(
        &w.join("dep"),
        &[
            (".gitattributes", "data filter=lfs -text\n"),
            ("data", &pointer),
        ],
    );
    let rev = with_submodule(
        w,
        "dep",
        "inputs.self.lfs = true;",
        r#""sub-" + builtins.readFile ./sub/data"#,
    );
    let flake = || {
        format!(
            "git+file://{}?rev={rev}&submodules=1#checks.x86_64-linux",
            w.join("repo").display()
        )
    };
    // the first run finds no object and no server, but makes the cache
    let cache = w.join("cache");
    assert!(job_name(&bin, Some(&cache), flake()).is_err());
    let objects = cache.join("iets/lfs");
    assert!(objects.is_dir(), "the LFS cache was not made");
    fs::write(objects.join(&oid), payload).unwrap();
    assert_eq!(
        job_name(&bin, Some(&cache), flake()).unwrap(),
        "sub-smudged"
    );
}
