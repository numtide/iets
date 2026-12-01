//! Import from derivation, against the fixture's daemon.
#![cfg(unix)]

mod e2e;
mod hermetic;

use std::path::Path;
use std::process::Output;

use e2e::classic::{Checks, Farm, show};
use e2e::{Store, stderr, stdout};

/// A derivation named `NAME` whose builder runs `SCRIPT`.
const DRV: &str = r#"name: script: derivation {
  inherit name;
  system = "@SYSTEM@";
  builder = "@SHELL@";
  PATH = (import ./pkgs/env.nix).path;
  args = [ "-c" "echo building ${name} @NONCE@; ${script}" ];
}
"#;

fn eval(s: &Store, args: &[&str]) -> Output {
    s.iets().arg("eval").args(args).output().unwrap()
}

fn fixture(s: &Store) {
    s.write("drv.nix", DRV);
}

#[test]
fn an_import_builds_the_derivation() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"import (import ./drv.nix "value.nix" "echo '{ a = 40 + 2; }' > $out")"#,
    );
    for workers in ["1", "4"] {
        let o = eval(&s, &["--workers", workers, "--json", "import.nix"]);
        assert!(o.status.success(), "{}", stderr(&o));
        assert_eq!(stdout(&o).trim_end(), r#"{"a":42}"#);
    }
}

#[test]
fn every_reader_builds() {
    let s = store!();
    fixture(&s);
    s.write(
        "read.nix",
        r#"let
  drv = import ./drv.nix;
  dir = drv "dir" "mkdir $out; echo text > $out/file";
in {
  file = builtins.readFile "${dir}/file";
  dir = builtins.readDir dir;
  exists = builtins.pathExists "${drv "exists" "echo > $out"}";
  type = builtins.readFileType "${drv "type" "mkdir $out"}";
  hash = builtins.hashFile "sha256" "${drv "hash" "printf x > $out"}";
}
"#,
    );
    let o = eval(&s, &["--json", "--strict", "read.nix"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["file"], "text\n");
    assert_eq!(v["dir"]["file"], "regular");
    assert_eq!(v["exists"], true);
    assert_eq!(v["type"], "directory");
    assert_eq!(
        v["hash"],
        "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881"
    );
}

#[test]
fn the_context_of_a_read_names_the_references_of_the_output() {
    let s = store!();
    fixture(&s);
    s.write(
        "refs.nix",
        r#"let
  drv = import ./drv.nix;
  dep = drv "dep" "echo dep > $out";
  out = drv "out" "echo ${dep} > $out";
in builtins.attrNames (builtins.getContext (builtins.readFile out))
"#,
    );
    let o = eval(&s, &["--json", "refs.nix"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let names: Vec<String> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].ends_with("-dep"), "{names:?}");
}

#[test]
fn a_failed_build_fails_the_evaluation() {
    let s = store!();
    fixture(&s);
    s.write(
        "bad.nix",
        r#"(builtins.tryEval (import (import ./drv.nix "bad" "echo about to fail; exit 1"))).success"#,
    );
    let o = eval(&s, &["bad.nix"]);
    let err = stderr(&o);
    assert!(!o.status.success(), "{err}");
    assert_eq!(stdout(&o), "", "tryEval does not catch a failed build");
    assert!(err.contains("-bad.drv"), "{err}");
    assert!(err.contains("about to fail"), "the log: {err}");
    // the store's full message, as Nix prints it
    assert!(err.contains("error: Cannot build '"), "{err}");
    let reason = "Reason: builder failed with exit code 1.";
    assert!(err.contains(reason), "{err}");
}

/// `--builder` names where an import builds, and a place that does not
/// share this machine's store is refused before anything is built there.
#[test]
fn eval_takes_a_builder() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"import (import ./drv.nix "there.nix" "echo 3 > $out")"#,
    );
    let o = eval(&s, &["--builder", "ssh-ng://nowhere.invalid", "import.nix"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(3), "{err}");
    assert!(err.contains("does not share this machine's store"), "{err}");

    let url = format!("unix://{}", s.socket().display());
    let o = eval(&s, &["--builder", &url, "import.nix"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "3");
}

#[test]
fn the_setting_forbids_the_build() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"import (import ./drv.nix "forbidden.nix" "echo 1 > $out")"#,
    );
    let off = ["--option", "allow-import-from-derivation", "false"];
    let o = eval(&s, &[off.as_slice(), &["import.nix"]].concat());
    let err = stderr(&o);
    assert!(!o.status.success(), "{err}");
    assert!(
        err.contains(
            "during evaluation because the option 'allow-import-from-derivation' is disabled"
        ),
        "{err}"
    );
    assert!(!err.contains("building forbidden.nix"), "{err}");

    let trace = ["--option", "trace-import-from-derivation", "true"];
    let o = eval(&s, &[trace.as_slice(), &["import.nix"]].concat());
    let err = stderr(&o);
    assert!(o.status.success(), "{err}");
    assert!(
        err.contains("during evaluation due to an import from derivation"),
        "{err}"
    );
}

/// A cache hit needs no output.
#[test]
fn a_cache_hit_needs_no_output() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"let d = import ./drv.nix "cached.nix" "echo 7 > $out"; in { v = import d; p = d.outPath; }"#,
    );
    let run = || eval(&s, &["--json", "--strict", "--timings", "import.nix"]);
    let cold = run();
    assert!(cold.status.success(), "{}", stderr(&cold));
    assert!(
        stderr(&cold).contains("building cached.nix"),
        "{}",
        stderr(&cold)
    );
    let v: serde_json::Value = serde_json::from_slice(&cold.stdout).unwrap();
    let out = v["p"].as_str().unwrap();
    assert!(Path::new(out).exists());

    let warm = run();
    assert_eq!(warm.stdout, cold.stdout);
    assert!(stderr(&warm).contains("cache: hit"), "{}", stderr(&warm));

    s.nix_store(&["--delete", out]);
    assert!(!Path::new(out).exists());
    let gone = run();
    assert_eq!(gone.stdout, cold.stdout);
    assert!(stderr(&gone).contains("cache: hit"), "{}", stderr(&gone));
    assert!(!Path::new(out).exists(), "a hit builds nothing");

    s.write(
        "import.nix",
        r#"let d = import ./drv.nix "cached.nix" "echo 7 > $out"; in { p = d.outPath; v = import d; }"#,
    );
    let again = run();
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(Path::new(out).exists());
}

/// primops.cc:realiseContext allows the whole closure. The files are in a
/// directory of their own, so the fixture's store is outside the project.
#[test]
fn a_pure_evaluation_reads_the_closure_of_an_output() {
    let s = store!();
    // no PATH from outside the project
    s.write(
        "pure/drv.nix",
        &DRV.replace("  PATH = (import ./pkgs/env.nix).path;\n", ""),
    );
    s.write(
        "pure/closure.nix",
        r#"let
  drv = import ./drv.nix;
  dep = drv "dep.nix" "echo 5 > $out";
  out = drv "out.nix" "echo 'import ${dep}' > $out";
in import out
"#,
    );
    let o = eval(&s, &["--pure-eval", "pure/closure.nix"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "5");

    let other = s.nix_store(&["--add", s.write("other", "1").to_str().unwrap()]);
    s.write(
        "pure/other.nix",
        &format!(
            r#"let out = import ./drv.nix "unrelated.nix" "echo 1 > $out"; in import out + builtins.readFile {other}"#
        ),
    );
    let o = eval(&s, &["--pure-eval", "pure/other.nix"]);
    let err = stderr(&o);
    assert!(!o.status.success(), "{}", stdout(&o));
    assert!(err.contains("-other"), "{err}");
}

#[test]
fn many_imports_give_one_answer_at_any_worker_count() {
    let s = store!();
    fixture(&s);
    s.write(
        "many.nix",
        r#"let drv = import ./drv.nix; in
builtins.genList (i: import (drv "n${toString i}.nix" "echo ${toString i} > $out")) 24
"#,
    );
    for workers in ["4", "1"] {
        let o = eval(
            &s,
            &[
                "--workers",
                workers,
                "--json",
                "--no-tracing-cache",
                "many.nix",
            ],
        );
        assert!(o.status.success(), "{}", stderr(&o));
        let v: Vec<u64> = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v, (0..24).collect::<Vec<u64>>());
    }
}

#[test]
fn a_build_builds_its_imports_first() {
    let s = store!();
    fixture(&s);
    s.write(
        "root.nix",
        r#"let
  drv = import ./drv.nix;
  word = import (drv "word.nix" "echo '\"hello\"' > $out");
in drv "root" "echo ${word} > $out"
"#,
    );
    let build = |extra: &[&str]| {
        let o = s
            .iets()
            .args(["build", "--builder", "daemon"])
            .args(extra)
            .arg("root.nix")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
        o
    };
    let o = build(&["--no-tracing-cache"]);
    let err = stderr(&o);
    let (word, root) = (err.find("building word.nix"), err.find("building root"));
    assert!(word.is_some() && word < root, "{err}");
    let out = stdout(&o);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "hello\n");

    assert_eq!(stdout(&build(&[])), out);
    assert_eq!(stdout(&build(&[])), out);
}

/// The classic names build an import themselves where Nix builds one, and
/// leave the read-only `nix-instantiate --eval` to the real nix.
#[test]
fn the_classic_names_build_their_imports() {
    let s = store!();
    let f = Farm::new(&s);
    fixture(&s);
    let mut c = Checks::default();
    let word = |name: &str| {
        format!(r#"import (import ./drv.nix "{name}.nix" "echo '\"{name}\"' > $out")"#)
    };
    for (name, args) in [
        ("nix-build", &["--no-out-link", "classic.nix"][..]),
        ("nix-instantiate", &["classic.nix"]),
        (
            "nix-instantiate",
            &["--eval", "--read-write-mode", "value.nix"],
        ),
        ("nix", &["eval", "--impure", "-f", "value.nix"]),
        (
            "nix",
            &[
                "build",
                "--impure",
                "--no-link",
                "--print-out-paths",
                "-f",
                "classic.nix",
            ],
        ),
    ] {
        let tag = format!("{name}-{}", args[0].trim_start_matches('-'));
        s.write("value.nix", &word(&tag));
        s.write(
            "classic.nix",
            &format!(
                r#"import ./drv.nix "root-{tag}" "echo ${{{}}} > $out""#,
                word(&tag)
            ),
        );
        let b = f.both(name, args);
        let label = format!("{name} {args:?}");
        c.same(&label, &b);
        let err = stderr(&b.ours);
        c.check(
            &format!("{label} builds the import itself"),
            b.ours.status.success()
                && !err.contains("falling back")
                && err.contains(&format!("building {tag}.nix")),
            show(&b),
        );
    }

    s.write("value.nix", &word("read-only"));
    let why = f.reason("nix-instantiate", &["--eval", "value.nix"]);
    c.check(
        "a read-only nix-instantiate falls back",
        why.contains("falling back to nix-instantiate") && !why.contains("building read-only"),
        why,
    );
}

/// An import whose build takes a second and gives `"START-END"` in ns.
const TIMED: &str = r#"i: import (import ./drv.nix "t${toString i}.nix"
  "s=$(date +%s%N); sleep 1; printf '\"%s-%s\"' $s $(date +%s%N) > $out")
"#;

/// The `START-END` intervals in `text`, by start.
fn intervals(text: &str) -> Vec<(u128, u128)> {
    let mut all: Vec<(u128, u128)> = text
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter_map(|w| {
            let (a, b) = w.split_once('-')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .collect();
    all.sort();
    all
}

#[test]
fn builds_behind_a_certain_fan_out_run_at_once() {
    let s = store!();
    fixture(&s);
    s.write("timed.nix", TIMED);
    s.write("deep.nix", "builtins.genList (import ./timed.nix) 8\n");
    s.write(
        "coerce.nix",
        r#"builtins.concatStringsSep " " (map (i: import ./timed.nix (i + 8)) (builtins.genList (i: i) 8))"#,
    );
    for args in [&["--strict", "deep.nix"][..], &["--raw", "coerce.nix"]] {
        let common = ["--workers", "4", "--no-tracing-cache"];
        let o = eval(&s, &[common.as_slice(), args].concat());
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
        let ran = intervals(&stdout(&o));
        assert_eq!(ran.len(), 8, "{args:?}: {}", stdout(&o));
        let overlaps = ran.windows(2).filter(|w| w[1].0 < w[0].1).count();
        assert!(overlaps > 0, "{args:?}: no two builds overlap: {ran:?}");
    }
}

/// `any` stops at the first true element, so a helper that runs ahead of it
/// may meet an import the program never asks for. It starts no build.
#[test]
fn a_guessed_fan_out_starts_no_build() {
    let s = store!();
    fixture(&s);
    s.write(
        "any.nix",
        r#"let drv = import ./drv.nix; in
builtins.any (x: x) ([ true ] ++ builtins.genList (i: import (drv "g${toString i}.nix" "echo true > $out")) 16)
"#,
    );
    for _ in 0..3 {
        let o = eval(&s, &["--workers", "4", "--no-tracing-cache", "any.nix"]);
        let err = stderr(&o);
        assert!(o.status.success(), "{err}");
        assert_eq!(stdout(&o), "true");
        assert!(!err.contains("building g"), "{err}");
    }
}
