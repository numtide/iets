//! Import from derivation, against the fixture's daemon.
#![cfg(unix)]

use iets_e2e::{e2e, store};

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use e2e::classic::{Checks, Farm, show};
use e2e::{Store, ok, resolved, stderr, stdout};

/// A derivation named `NAME` whose builder runs `SCRIPT`. End a script in
/// a shell builtin: bash execs a last program, and the daemon then kills
/// the builder about one run in a hundred.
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

/// [`eval`] with four workers and no cache, so helpers reach the imports.
fn eval4(s: &Store, args: &[&str]) -> Output {
    eval(
        s,
        &[&["--workers", "4", "--no-tracing-cache"], args].concat(),
    )
}

/// The stdout of a run that must succeed.
fn out(o: Output) -> String {
    assert!(o.status.success(), "{}", stderr(&o));
    stdout(&o)
}

fn json(o: Output) -> serde_json::Value {
    serde_json::from_str(&out(o)).unwrap()
}

fn fixture(s: &Store) {
    s.write("drv.nix", DRV);
}

/// [`fixture`] in a directory of its own, with no `PATH` from outside it,
/// so the fixture's store is outside the project.
fn pure_fixture(s: &Store) {
    let drv = DRV.replace("  PATH = (import ./pkgs/env.nix).path;\n", "");
    s.write("pure/drv.nix", &drv);
}

/// Every reader builds what it reads, at any worker count, and the context
/// of a read lists the references of the output.
#[test]
fn every_reader_builds() {
    let s = store!();
    fixture(&s);
    s.write(
        "read.nix",
        r#"let
  drv = import ./drv.nix;
  dir = drv "dir" "mkdir $out; echo text > $out/file";
  dep = drv "dep" "echo dep > $out";
in {
  value = import (drv "value.nix" "echo '{ a = 40 + 2; }' > $out");
  file = builtins.readFile "${dir}/file";
  dir = builtins.readDir dir;
  exists = builtins.pathExists "${drv "exists" "echo > $out"}";
  type = builtins.readFileType "${drv "type" "mkdir $out; true"}";
  hash = builtins.hashFile "sha256" "${drv "hash" "printf x > $out"}";
  refs = builtins.attrNames (builtins.getContext (builtins.readFile (drv "out" "echo ${dep} > $out")));
}
"#,
    );
    for workers in ["1", "4"] {
        let v = json(eval(&s, &["--workers", workers, "--json", "read.nix"]));
        assert_eq!(v["value"], serde_json::json!({ "a": 42 }));
        assert_eq!(v["file"], "text\n");
        assert_eq!(v["dir"]["file"], "regular");
        assert_eq!(v["exists"], true);
        assert_eq!(v["type"], "directory");
        let sha = "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881";
        assert_eq!(v["hash"], sha);
        let refs = v["refs"].as_array().unwrap();
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert!(refs[0].as_str().unwrap().ends_with("-dep"), "{refs:?}");
    }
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

/// An unreachable `--builder` is an unsupported import, which classic mode
/// hands to the real nix.
#[test]
fn eval_takes_a_builder() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"import (import ./drv.nix "there.nix" "echo 3 > $out")"#,
    );
    let none = "unix:///nonexistent/socket";
    let o = eval(&s, &["--builder", none, "import.nix"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(3), "{err}");
    assert!(err.contains("/nonexistent/socket"), "{err}");

    let url = format!("unix://{}", s.socket().display());
    assert_eq!(out(eval(&s, &["--builder", &url, "import.nix"])), "3");
}

/// Without the tracing cache an import renders the ATerms it uploads from
/// the attrs. A `__toString` does not run again, so its `trace` prints
/// once. Covers structured attrs, `__json`, a dependency and a `.drv`
/// read back.
#[test]
fn an_import_renders_the_aterms_it_uploads() {
    let s = store!();
    s.write(
        "source.nix",
        r#"let
  drv = attrs: derivation ({
    system = "@SYSTEM@";
    builder = "@SHELL@";
    nonce = "@NONCE@";
  } // attrs);
  tagged = { __toString = _: builtins.trace "to-string ran" "tagged"; };
  dep = drv {
    name = "sa-dep";
    __structuredAttrs = true;
    note = { a = [ 1 "x" ]; b = tagged; };
    args = [ "-c" "source $NIX_ATTRS_SH_FILE; echo dep > \${outputs[out]}" ];
  };
  top = drv {
    name = "sa-top.nix";
    tag = tagged;
    inherit dep;
    args = [ "-c" "printf '\"%s\"' \"$tag\" > $out" ];
  };
  json = drv {
    name = "json-top.nix";
    __json = { __toString = _: builtins.trace "json ran" ''{"a":1}''; };
    args = [ "-c" "source $NIX_ATTRS_SH_FILE; echo '{ a = 1; }' > \${outputs[out]}" ];
  };
  plain = drv { name = "plain"; };
in {
  tagged = import top;
  json = (import json).a;
  text = builtins.substring 0 6 (builtins.readFile plain.drvPath);
}
"#,
    );
    let args = [
        "--workers",
        "1",
        "--no-tracing-cache",
        "--json",
        "source.nix",
    ];
    let o = eval(&s, &args);
    let err = stderr(&o);
    let v = json(o);
    assert_eq!(
        v,
        serde_json::json!({ "tagged": "tagged", "json": 1, "text": "Derive" })
    );
    assert_eq!(err.matches("to-string ran").count(), 2, "{err}");
    assert_eq!(err.matches("json ran").count(), 1, "{err}");
}

/// The setting and `--readonly-mode`, which writes to no store, refuse the
/// build, as Nix does. A read-only run reads an output that is there.
#[test]
fn an_import_is_not_built_when_told_not_to() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"import (import ./drv.nix "refused.nix" "echo 5 > $out")"#,
    );
    let refused = |flags: &[&str], why: &str| {
        let o = eval(&s, &[flags, &["--no-tracing-cache", "import.nix"]].concat());
        let err = stderr(&o);
        assert!(!o.status.success(), "{err}");
        assert!(err.contains(why), "{err}");
        assert!(!err.contains("building refused.nix"), "{err}");
    };
    let off = ["--option", "allow-import-from-derivation", "false"];
    refused(
        &off,
        "because the option 'allow-import-from-derivation' is disabled",
    );
    refused(&["--readonly-mode"], "refused.nix.drv");

    let trace = ["--option", "trace-import-from-derivation", "true"];
    let o = eval(&s, &[trace.as_slice(), &["import.nix"]].concat());
    let err = stderr(&o);
    assert_eq!(out(o), "5");
    let warning = "during evaluation due to an import from derivation";
    assert!(err.contains(warning), "{err}");
    let ro = ["--readonly-mode", "--no-tracing-cache", "import.nix"];
    assert_eq!(out(eval(&s, &ro)), "5");
}

#[test]
fn a_cache_hit_needs_no_output() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"let d = import ./drv.nix "cached.nix" "echo 7 > $out"; in { v = import d; p = d.outPath; }"#,
    );
    let run = || {
        let o = eval(&s, &["--json", "--strict", "--timings", "import.nix"]);
        let err = stderr(&o);
        (out(o), err)
    };
    let (cold, err) = run();
    assert!(err.contains("building cached.nix"), "{err}");
    let v: serde_json::Value = serde_json::from_str(&cold).unwrap();
    let path = v["p"].as_str().unwrap();
    assert!(Path::new(path).exists());

    let (warm, err) = run();
    assert_eq!(warm, cold);
    assert!(err.contains("cache: hit"), "{err}");

    s.nix_store(&["--delete", path]);
    assert!(!Path::new(path).exists());
    let (gone, err) = run();
    assert_eq!(gone, cold);
    assert!(err.contains("cache: hit"), "{err}");
    assert!(!Path::new(path).exists(), "a hit builds nothing");

    s.write(
        "import.nix",
        r#"let d = import ./drv.nix "cached.nix" "echo 7 > $out"; in { p = d.outPath; v = import d; }"#,
    );
    run();
    assert!(Path::new(path).exists());
}

/// A read-only run builds nothing. After a recorded run built the output and
/// the output is gone, a read-only run must refuse as it does with no cache.
#[test]
fn a_read_only_run_does_not_replay_a_build() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"let d = import ./drv.nix "rocache.nix" "echo 7 > $out"; in { v = import d; p = d.outPath; }"#,
    );
    let args = ["--json", "--strict", "--timings", "import.nix"];
    let cold = eval(&s, &args);
    let v: serde_json::Value = serde_json::from_str(&out(cold)).unwrap();
    let path = v["p"].as_str().unwrap();
    s.nix_store(&["--delete", path]);
    assert!(!Path::new(path).exists());

    let fresh = eval(
        &s,
        &[&["--readonly-mode", "--no-tracing-cache"], &args[..]].concat(),
    );
    assert!(
        !fresh.status.success(),
        "fresh read-only run: {}",
        stderr(&fresh)
    );

    let cached = eval(&s, &[&["--readonly-mode"], &args[..]].concat());
    let err = stderr(&cached);
    assert!(
        !cached.status.success(),
        "a read-only run with the cache printed {} ({err})",
        stdout(&cached)
    );
}

/// A read-only run that found the output records that it read it: its own
/// entry is a hit while the output is there, and no longer once it is gone.
#[test]
fn a_read_only_run_does_not_replay_itself_without_the_output() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"let d = import ./drv.nix "roself.nix" "echo 7 > $out"; in { v = import d; p = d.outPath; }"#,
    );
    let args = ["--json", "--strict", "--timings", "import.nix"];
    let built = out(eval(&s, &args));
    let v: serde_json::Value = serde_json::from_str(&built).unwrap();
    let path = v["p"].as_str().unwrap();

    let read_only = || eval(&s, &[&["--readonly-mode"], &args[..]].concat());
    assert_eq!(out(read_only()), built);
    let again = read_only();
    let err = stderr(&again);
    assert_eq!(out(again), built);
    assert!(err.contains("cache: hit"), "{err}");

    s.nix_store(&["--delete", path]);
    assert!(!Path::new(path).exists());
    let gone = read_only();
    let err = stderr(&gone);
    assert!(
        !gone.status.success(),
        "a read-only run without the output printed {} ({err})",
        stdout(&gone)
    );
}

/// A path seen missing below an output is still missing once the output
/// is gone, so the entry has to hold that the output itself was there.
#[test]
fn a_read_only_run_that_saw_a_path_missing_needs_the_output() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"let d = import ./drv.nix "romiss" "mkdir $out"; in { v = builtins.pathExists "${d}/nothing"; p = d.outPath; }"#,
    );
    let args = ["--json", "--strict", "--timings", "import.nix"];
    let built = out(eval(&s, &args));
    let v: serde_json::Value = serde_json::from_str(&built).unwrap();
    assert_eq!(v["v"], false);
    let path = v["p"].as_str().unwrap();

    let read_only = || eval(&s, &[&["--readonly-mode"], &args[..]].concat());
    assert_eq!(out(read_only()), built);
    let again = read_only();
    let err = stderr(&again);
    assert_eq!(out(again), built);
    assert!(err.contains("cache: hit"), "{err}");

    s.nix_store(&["--delete", path]);
    assert!(!Path::new(path).exists());
    let gone = read_only();
    let err = stderr(&gone);
    assert!(
        !gone.status.success(),
        "a read-only run without the output printed {} ({err})",
        stdout(&gone)
    );
}

/// primops.cc:realiseContext allows the whole closure.
#[test]
fn a_pure_evaluation_reads_the_closure_of_an_output() {
    let s = store!();
    pure_fixture(&s);
    s.write(
        "pure/closure.nix",
        r#"let
  drv = import ./drv.nix;
  dep = drv "dep.nix" "echo 5 > $out";
  out = drv "out.nix" "echo 'import ${dep}' > $out";
in import out
"#,
    );
    assert_eq!(out(eval(&s, &["--pure-eval", "pure/closure.nix"])), "5");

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
        let args = ["--workers", workers, "--json", "--no-tracing-cache"];
        let o = eval(&s, &[args.as_slice(), &["many.nix"]].concat());
        let v: Vec<u64> = serde_json::from_str(&out(o)).unwrap();
        assert_eq!(v, (0..24).collect::<Vec<u64>>());
    }
}

/// A link in a path of the closure is judged where it leads, also on the first
/// read under that path.
#[test]
fn a_link_out_of_the_closure_of_an_output_is_forbidden() {
    let s = store!();
    pure_fixture(&s);
    let secret = s.write("secret.nix", "\"outside\"");
    let tools = resolved("ln");
    let make = format!(
        "PATH={}; mkdir $out; ln -s {} $out/default.nix; ln -s {} $out/dir; echo 5 > $out/ok",
        tools.parent().unwrap().display(),
        secret.display(),
        s.dir().display()
    );
    let read = |name: &str, expr: &str| {
        let file = format!("pure/{name}.nix");
        s.write(
            &file,
            &format!(
                r#"let
  drv = import ./drv.nix;
  dep = drv "dep-{name}" "{make}";
  out = drv "out-{name}" "echo ${{dep}} > $out";
  # the context of `out` alone, so that its closure is what allows `at`
  at = builtins.appendContext
    (builtins.unsafeDiscardStringContext "${{dep}}")
    (builtins.getContext "${{out}}");
in {expr}
"#
            ),
        );
        eval(&s, &["--pure-eval", "--json", &file])
    };
    assert_eq!(
        out(read("ok", r#"builtins.readFile "${at}/ok""#)),
        r#""5\n""#
    );
    for (name, expr) in [
        ("import", "import at"),
        ("scoped", "builtins.scopedImport { } at"),
        ("file", r#"builtins.readFile "${at}/default.nix""#),
        ("below", r#"builtins.readFile "${at}/dir/secret.nix""#),
        ("dir", r#"builtins.readDir "${at}/dir""#),
        ("type", r#"builtins.readFileType "${at}/dir/secret.nix""#),
        ("hash", r#"builtins.hashFile "sha256" "${at}/default.nix""#),
        (
            "path",
            r#"builtins.path { path = "${at}/default.nix"; name = "x"; }"#,
        ),
    ] {
        let o = read(name, expr);
        let err = stderr(&o);
        assert!(!o.status.success(), "{name}: {}", stdout(&o));
        assert!(err.contains("is forbidden in pure"), "{name}: {err}");
    }
    let exists = r#"builtins.pathExists "${at}/dir/secret.nix""#;
    assert_eq!(out(read("exists", exists)), "false");
}

/// The same holds for an output that is read from the outputs cache.
#[cfg(target_os = "linux")]
#[test]
fn a_link_out_of_a_copied_output_is_forbidden() {
    let s = store!();
    pure_fixture(&s);
    let b = s.builder("far", &[]);
    let secret = s.write("secret.nix", "\"outside\"");
    let tools = resolved("ln");
    s.write(
        "pure/far.nix",
        &format!(
            r#"let
  out = import ./drv.nix "far" "PATH={}; mkdir $out; ln -s {} $out/default.nix; echo 5 > $out/ok.nix";
in {{
  ok = import "${{out}}/ok.nix";
  import = import out;
  file = builtins.readFile "${{out}}/default.nix";
}}
"#,
            tools.parent().unwrap().display(),
            secret.display()
        ),
    );
    let read = |attr: &str| {
        let args = ["--pure-eval", "--builder", &b.url(), "-A", attr];
        eval(&s, &[args.as_slice(), &["pure/far.nix"]].concat())
    };
    assert_eq!(out(read("ok")), "5");
    for attr in ["import", "file"] {
        let o = read(attr);
        let err = stderr(&o);
        assert!(!o.status.success(), "{attr}: {}", stdout(&o));
        assert!(err.contains("is forbidden in pure"), "{attr}: {err}");
    }
}

/// With a builder that has its own store, the output is read from the
/// outputs cache.
#[cfg(target_os = "linux")]
#[test]
fn an_output_of_another_store_is_read_from_the_cache() {
    let s = store!();
    fixture(&s);
    let b = s.builder("far", &[]);
    s.write(
        "far.nix",
        r#"let
  drv = import ./drv.nix;
  dep = drv "dep" "echo dep > $out";
  # three paths of the closure: one a file imports, one a link leads to, and
  # one nothing reads
  named = drv "named.nix" "echo 5 > $out";
  target = drv "target.nix" "echo 7 > $out";
  unread = drv "unread" "echo unread > $out";
  # a directory behind a link: a file in it keeps the path it was imported by
  tree = drv "tree" "mkdir $out; echo 'baseNameOf (toString ./.)' > $out/base.nix";
  out = drv "far" "mkdir $out; echo ${dep} ${unread} > $out/refs; echo '{ a = 6 * 7; }' > $out/default.nix; ln -s default.nix $out/link.nix; echo 'import ${named}' > $out/names.nix; ln -s ${target} $out/leads.nix; ln -s ${tree} $out/dir; true";
in {
  path = out.outPath;
  value = (import out).a;
  linked = (import "${out}/link.nix").a;
  named = import "${out}/names.nix";
  led = import "${out}/leads.nix";
  base = import "${out}/dir/base.nix";
  through = builtins.readFile "${out}/dir/base.nix";
  dir = builtins.attrNames (builtins.readDir out);
  refs = builtins.attrNames (builtins.getContext (builtins.readFile "${out}/refs"));
}
"#,
    );
    let run = |extra: &[&str]| {
        let args = [
            &["--builder", &b.url(), "--json", "--strict"],
            extra,
            &["far.nix"],
        ];
        eval(&s, &args.concat())
    };
    let cold = out(run(&["--no-tracing-cache"]));
    let v: serde_json::Value = serde_json::from_str(&cold).unwrap();
    assert_eq!(v["value"], 42);
    assert_eq!(v["linked"], 42);
    assert_eq!(v["named"], 5);
    assert_eq!(v["led"], 7);
    // the path keeps its text through the link, as with the kernel
    assert_eq!(v["base"], "dir");
    assert_eq!(v["through"], "baseNameOf (toString ./.)\n");
    let dir = [
        "default.nix",
        "dir",
        "leads.nix",
        "link.nix",
        "names.nix",
        "refs",
    ];
    assert_eq!(v["dir"], serde_json::json!(dir));
    let refs = v["refs"].as_array().unwrap();
    assert_eq!(refs.len(), 2, "{refs:?}");
    let named = |n: &str| refs.iter().any(|r| r.as_str().unwrap().ends_with(n));
    assert!(named("-dep") && named("-unread"), "{refs:?}");
    let path = v["path"].as_str().unwrap();
    assert!(!Path::new(path).exists(), "the output stays on the builder");
    assert!(b.real(path).exists());
    let cached = s.dir().join("cache/iets/outputs");
    let n = e2e::ls(&cached).iter().filter(|n| n.len() == 64).count();
    assert_eq!(n, 4, "the output and the three paths that were read");

    // the real nix gives the same value
    let real = ok(s
        .nix("nix-instantiate")
        .args(["--eval", "--strict", "--json", "--read-write-mode"])
        .arg("far.nix"));
    assert_eq!(
        v,
        serde_json::from_slice::<serde_json::Value>(&real.stdout).unwrap()
    );

    let again = run(&["--no-tracing-cache"]);
    let err = stderr(&again);
    assert_eq!(out(again), cold);
    assert!(!err.contains("copying path"), "{err}");

    // a cache hit does not need the copy
    assert_eq!(out(run(&["--timings"])), cold);
    fs::remove_dir_all(&cached).unwrap();
    let hit = run(&["--timings"]);
    let err = stderr(&hit);
    assert_eq!(out(hit), cold);
    assert!(err.contains("cache: hit"), "{err}");
}

/// A read-only run that read the copy has no hit once the copy is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_read_only_run_does_not_replay_itself_without_the_copy() {
    let s = store!();
    fixture(&s);
    let b = s.builder("rofar", &[]);
    s.write(
        "far.nix",
        r#"import (import ./drv.nix "rofar.nix" "echo 7 > $out")"#,
    );
    let url = b.url();
    let args = ["--builder", &url, "--timings", "far.nix"];
    assert_eq!(out(eval(&s, &args)), "7");

    let read_only = || eval(&s, &[&["--readonly-mode"], &args[..]].concat());
    assert_eq!(out(read_only()), "7");
    let again = read_only();
    let err = stderr(&again);
    assert_eq!(out(again), "7");
    assert!(err.contains("cache: hit"), "{err}");

    fs::remove_dir_all(s.dir().join("cache/iets/outputs")).unwrap();
    let gone = read_only();
    let err = stderr(&gone);
    assert!(
        !gone.status.success(),
        "a read-only run without the copy printed {} ({err})",
        stdout(&gone)
    );
}

/// A pure evaluation reads the closure of a copied output, also where the
/// local store has part of it.
#[cfg(target_os = "linux")]
#[test]
fn a_pure_evaluation_reads_the_closure_of_a_copied_output() {
    let s = store!();
    let b = s.builder("purefar", &[]);
    pure_fixture(&s);
    s.write(
        "pure/dep.nix",
        r#"import ./drv.nix "pdep.nix" "echo 5 > $out""#,
    );
    s.write(
        "pure/far.nix",
        r#"let
  drv = import ./drv.nix;
  out = drv "pout.nix" "echo 'import ${import ./dep.nix}' > $out";
in import out
"#,
    );
    let run = || {
        let args = ["--builder", &b.url(), "--pure-eval", "--no-tracing-cache"];
        eval(&s, &[args.as_slice(), &["pure/far.nix"]].concat())
    };
    // the dependency only on the builder
    assert_eq!(out(run()), "5");

    // and in the local store too
    let dep = ok(s.nix("nix-build").args(["--no-out-link", "pure/dep.nix"]));
    assert!(Path::new(stdout(&dep).trim()).exists());
    fs::remove_dir_all(s.dir().join("cache/iets/outputs")).unwrap();
    assert_eq!(out(run()), "5");
}

/// The same over `ssh-ng://`, with an `ssh` that runs a daemon on stdio.
#[cfg(target_os = "linux")]
#[test]
fn an_import_builds_over_ssh() {
    let s = store!();
    fixture(&s);
    let b = s.builder("overssh", &[]);
    let shim = format!(
        "#!/bin/sh\nNIX_REMOTE='{}' exec nix-daemon --stdio --option sandbox-fallback false --option sandbox-paths /nix/store\n",
        b.store()
    );
    let ssh = s.write("sshbin/ssh", &shim);
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        ssh.parent().unwrap().display(),
        std::env::var("PATH").unwrap()
    );
    s.write(
        "ssh.nix",
        r#"let
  drv = import ./drv.nix;
  dep = drv "ssh-dep" "echo dep > $out";
  out = drv "ssh-far" "mkdir $out; echo ${dep} > $out/refs; echo '{ a = 6 * 7; }' > $out/default.nix";
in {
  path = out.outPath;
  value = (import out).a;
  refs = builtins.attrNames (builtins.getContext (builtins.readFile "${out}/refs"));
}
"#,
    );
    let o = (s.iets().env("PATH", &path))
        .args(["eval", "--builder", "ssh-ng://shim", "--json", "--strict"])
        .args(["--no-tracing-cache", "ssh.nix"])
        .output()
        .unwrap();
    let v = json(o);
    assert_eq!(v["value"], 42);
    let refs = v["refs"].as_array().unwrap();
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert!(refs[0].as_str().unwrap().ends_with("-ssh-dep"), "{refs:?}");
    let out = v["path"].as_str().unwrap();
    assert!(!Path::new(out).exists(), "the output stays on the builder");
    assert!(b.real(out).exists());
}

/// A flake whose dev shell and formatter use a word from an import. `tag`
/// keeps each command's imports apart.
fn shell_flake(s: &Store, tag: &str) -> PathBuf {
    let dir = format!("flake-{tag}");
    for f in ["config.nix", "env.nix"] {
        let text = fs::read_to_string(s.pkgs().join(f)).unwrap();
        fs::create_dir_all(s.dir().join(&dir)).unwrap();
        fs::write(s.dir().join(&dir).join(f), text).unwrap();
    }
    let word = format!(
        r#"import (mkDerivation {{ name = "word-{tag}.nix"; buildCommand = "echo '\"word-{tag}\"' > $out"; }})"#
    );
    let shell = fs::read_to_string(s.pkgs().join("shell.nix")).unwrap();
    let shell = shell.replace(r#"FOO = "from-shell";"#, &format!("FOO = {word};"));
    assert!(shell.contains("word-"), "shell.nix has no FOO to replace");
    s.write(&format!("{dir}/shell.nix"), &shell);
    s.write(
        &format!("{dir}/flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}:
    let
      inherit (import ./config.nix) mkDerivation system shell;
      word = {word};
    in {{
      devShells.${{system}}.default = import ./shell.nix;
      formatter.${{system}} = mkDerivation {{
        name = "fmtprog";
        buildCommand = "mkdir -p $out/bin; echo '#!${{shell}}' > $out/bin/fmtprog; echo 'echo formatted-${{word}}' >> $out/bin/fmtprog; chmod +x $out/bin/fmtprog; true";
      }};
    }};
}}
"#
        ),
    );
    s.write(
        &format!("{dir}/flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    );
    s.dir().join(dir)
}

#[test]
fn the_shells_build_their_imports() {
    let s = store!();
    let f = Farm::new(&s);
    fixture(&s);
    let mut c = Checks::default();
    let ran = |c: &mut Checks, label: &str, tag: &str, o: Output, want: &str| {
        let (out, err) = (stdout(&o), stderr(&o));
        c.check(
            label,
            o.status.success()
                && out.contains(want)
                && !err.contains("falling back")
                && err.contains(&format!("word-{tag}.nix")),
            format!("exit {:?}\n{out}\n{err}", o.status.code()),
        );
    };

    let dir = shell_flake(&s, "env");
    let flake = format!("path:{}", dir.display());
    let o = s.iets().args(["print-dev-env", &flake]).output().unwrap();
    ran(&mut c, "print-dev-env", "env", o, "word-env");

    let dir = shell_flake(&s, "develop");
    let flake = format!("path:{}", dir.display());
    let o = (f.ours("nix").env("IETS_NIX_FALLBACK", "never"))
        .args(["develop", &flake, "-c", "sh", "-c", "echo $FOO"])
        .output()
        .unwrap();
    ran(&mut c, "nix develop", "develop", o, "word-develop");

    let dir = shell_flake(&s, "fmt");
    let o = (f.ours("nix").env("IETS_NIX_FALLBACK", "never"))
        .current_dir(&dir)
        .arg("fmt")
        .output()
        .unwrap();
    ran(&mut c, "nix fmt", "fmt", o, "formatted-word-fmt");

    s.write(
        "ifdshell/shell.nix",
        r#"derivation {
  name = "ifd-shell";
  system = "@SYSTEM@";
  builder = "@SHELL@";
  args = [ "-c" "echo hi > $out" ];
  MARK = import (import ../drv.nix "word-shell.nix" "echo '\"word-shell\"' > $out");
}
"#,
    );
    let shell = s.dir().join("ifdshell/shell.nix");
    let b = f.both_with(
        "nix-shell",
        &[shell.to_str().unwrap(), "--run", "echo $MARK"],
        |c| {
            c.env("NIX_BUILD_SHELL", e2e::resolved("bash"));
        },
    );
    c.same("nix-shell", &b);
    ran(&mut c, "nix-shell", "shell", b.ours, "word-shell");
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
    assert_eq!(fs::read_to_string(&out).unwrap(), "hello\n");

    assert_eq!(stdout(&build(&[])), out);
    assert_eq!(stdout(&build(&[])), out);
}

/// With `--no-instantiate`, which is read-only, the job that imports is an
/// error line.
#[test]
fn eval_jobs_builds_what_a_job_imports() {
    let s = store!();
    fixture(&s);
    let jobs = |tag: &str| {
        format!(
            r#"let
  drv = import ./drv.nix;
  word = import (drv "word-{tag}.nix" "echo '\"{tag}\"' > $out");
in {{
  plain = drv "plain-{tag}" "echo plain > $out";
  imports = drv "imports-${{word}}" "echo ${{word}} > $out";
}}
"#
        )
    };
    let run = |tag: &str, extra: &[&str]| {
        s.write("jobs.nix", &jobs(tag));
        let o = (s.iets().arg("eval-jobs").args(extra))
            .args(["--impure", "jobs.nix"])
            .output()
            .unwrap();
        let lines: Vec<serde_json::Value> = (stdout(&o).lines())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let line = |attr: &str| {
            let l = lines.iter().find(|l| l["attr"] == attr);
            l.unwrap_or_else(|| panic!("{attr}: {}\n{}", stdout(&o), stderr(&o)))
                .clone()
        };
        (o.status.code(), line("plain"), line("imports"), stderr(&o))
    };
    for (tag, extra) in [("procs", &[][..]), ("single", &["--max-memory-size", "0"])] {
        let (code, plain, imports, err) = run(tag, extra);
        assert_eq!(code, Some(0), "{tag}: {err}");
        assert!(plain["drvPath"].is_string(), "{tag}: {plain}");
        let name = imports["name"].as_str().unwrap_or_default();
        assert_eq!(name, format!("imports-{tag}"), "{tag}: {imports}\n{err}");
        assert!(err.contains(&format!("building word-{tag}.nix")), "{err}");
    }

    let (code, plain, imports, err) = run("readonly", &["--no-instantiate"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(plain["drvPath"].is_string(), "{plain}");
    let why = imports["error"].as_str().unwrap_or_default();
    assert!(why.contains("import from derivation"), "{imports}");
    assert!(!err.contains("building word-readonly"), "{err}");
}

#[test]
fn the_build_of_an_import_gets_the_commands_settings() {
    let s = store!();
    let f = Farm::new(&s);
    fixture(&s);
    s.write(
        "slow.nix",
        r#"import ./drv.nix "root" "echo ${import (import ./drv.nix "slow.nix" "sleep 20; echo 1 > $out")} > $out""#,
    );
    let o = (f.ours("nix-build").env("IETS_NIX_FALLBACK", "never"))
        .args(["--option", "timeout", "1", "--no-out-link", "slow.nix"])
        .output()
        .unwrap();
    let err = stderr(&o);
    assert!(!o.status.success(), "{err}");
    assert!(err.contains("timed out after 1 seconds"), "{err}");
    assert!(!err.contains("falling back"), "{err}");

    s.write(
        "jobs.nix",
        r#"{ a = import ./drv.nix "a-${import (import ./drv.nix "capped.nix" "echo '\"x\"' > $out")}" "echo > $out"; }"#,
    );
    let o = (s.iets().args(["eval-jobs", "--max-jobs", "0", "--impure"]))
        .arg("jobs.nix")
        .output()
        .unwrap();
    let line: serde_json::Value = serde_json::from_str(stdout(&o).lines().next().unwrap())
        .unwrap_or_else(|e| panic!("{e}: {}\n{}", stdout(&o), stderr(&o)));
    let why = line["error"].as_str().unwrap_or_default();
    assert!(why.contains("max-jobs"), "{line}\n{}", stderr(&o));
}

/// Two packages whose names come from an import. `@TAG@` keeps each
/// command's imports apart.
const NAMED: &str = r#"let
  drv = import ./drv.nix;
  word = w: import (drv "word-${w}.nix" "echo '\"${w}\"' > $out");
in {
  a = drv "pkg-${word "@TAG@a"}" "echo a > $out";
  b = drv "pkg-${word "@TAG@b"}" "echo b > $out";
}
"#;

#[test]
fn the_other_commands_build_their_imports() {
    let s = store!();
    let f = Farm::new(&s);
    fixture(&s);
    let mut c = Checks::default();
    let mut ours = |tag: &str, args: &[&str], code: i32, stdout_has: &str| {
        s.write("named.nix", &NAMED.replace("@TAG@", tag));
        let o = s.iets().args(args).output().unwrap();
        let (out, err) = (stdout(&o), stderr(&o));
        c.check(
            &format!("iets {args:?}"),
            o.status.code() == Some(code)
                && out.contains(stdout_has)
                && err.contains(&format!("building word-{tag}a.nix")),
            format!("exit {:?}\n{out}\n{err}", o.status.code()),
        );
    };
    // the sides differ: exit 1
    ours(
        "diff",
        &["diff", "-A", "a", "-A", "b", "named.nix"],
        1,
        "pkg-diff",
    );
    let search = ["search", "--json", "./named.nix", "^"];
    ours("search", &search, 0, "pkg-searchb");
    let resolve = ["plumbing", "resolve", "--impure", "-A", "a", "named.nix"];
    ours("resolve", &resolve, 0, "-pkg-resolvea.drv");

    s.write("named.nix", &NAMED.replace("@TAG@", "show"));
    let b = f.both(
        "nix",
        &["derivation", "show", "--impure", "-f", "named.nix", "a"],
    );
    c.same("nix derivation show", &b);
    let err = stderr(&b.ours);
    c.check(
        "nix derivation show builds the import itself",
        b.ours.status.success()
            && !err.contains("falling back")
            && err.contains("building word-showa.nix"),
        show(&b),
    );
}

#[test]
fn the_classic_names_build_their_imports() {
    let s = store!();
    let f = Farm::new(&s);
    fixture(&s);
    let mut c = Checks::default();
    let word = |name: &str| {
        format!(r#"import (import ./drv.nix "{name}.nix" "echo '\"{name}\"' > $out")"#)
    };
    for (name, line) in [
        ("nix-build", "--no-out-link classic.nix"),
        ("nix-instantiate", "classic.nix"),
        ("nix-instantiate", "--eval --read-write-mode value.nix"),
        ("nix", "eval --impure -f value.nix"),
        (
            "nix",
            "build --impure --no-link --print-out-paths -f classic.nix",
        ),
    ] {
        let args: Vec<&str> = line.split(' ').collect();
        let tag = format!("{name}-{}", args[0].trim_start_matches('-'));
        s.write("value.nix", &word(&tag));
        s.write(
            "classic.nix",
            &format!(
                r#"import ./drv.nix "root-{tag}" "echo ${{{}}} > $out""#,
                word(&tag)
            ),
        );
        let b = f.both(name, &args);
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
        let ran = intervals(&out(eval4(&s, args)));
        assert_eq!(ran.len(), 8, "{args:?}");
        let overlaps = ran.windows(2).filter(|w| w[1].0 < w[0].1).count();
        assert!(overlaps > 0, "{args:?}: no two builds overlap: {ran:?}");
    }
}

/// An import gives four more. A helper gave up the first for its build, and
/// forces it again when it is built, so the builds behind it run at once and
/// not as the demand path gets to them.
#[test]
fn builds_behind_a_built_import_run_at_once() {
    let s = store!(("max-jobs", "8"));
    fixture(&s);
    s.write("timed.nix", TIMED);
    s.write(
        "nested.nix",
        r#"let
  inner = import ./drv.nix "inner.nix"
    "echo 'timed: builtins.genList timed 4' > $out";
  # long enough for the others to be built and read on a slow machine
  slow = import ./drv.nix "slow.nix"
    "s=$(date +%s%N); sleep 5; printf '\"%s-%s\"' $s $(date +%s%N) > $out";
  one = i: if i == 0 then import slow else import inner (import ./timed.nix);
in
builtins.genList one 4
"#,
    );
    let o = eval4(&s, &["--strict", "nested.nix"]);
    let dbg = stderr(&o);
    let mut ran = intervals(&out(o));
    ran.dedup();
    // the demand path waits for the first element while the others are read
    let meanwhile = ran.iter().filter(|r| r.0 < ran[0].1).count();
    assert_eq!(
        meanwhile, 5,
        "builds waited for the demand path: {ran:?}\n{dbg}"
    );
}

/// The first element throws after a slow build, so helpers start builds
/// the program never reaches. They print nothing.
#[test]
fn a_build_nobody_asked_for_says_nothing() {
    let s = store!();
    fixture(&s);
    s.write(
        "unasked.nix",
        r#"let
  drv = import ./drv.nix;
  first = import (drv "asked.nix" "sleep 1; echo 1 > $out") + throw "stop";
  bad = i: import (drv "unasked${toString i}.nix" "echo about to fail; exit 1");
in (builtins.tryEval (builtins.deepSeq ([ first ] ++ builtins.genList bad 8) 1)).success
"#,
    );
    let o = eval4(&s, &["unasked.nix"]);
    let err = stderr(&o);
    assert!(o.status.success(), "{err}");
    assert_eq!(stdout(&o), "false");
    assert!(err.contains("building asked.nix"), "{err}");
    assert!(!err.contains("unasked"), "{err}");
    assert!(!err.contains("about to fail"), "{err}");
}

/// `any` stops early, so a helper ahead of it starts no build.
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
        let o = eval4(&s, &["any.nix"]);
        let err = stderr(&o);
        assert!(o.status.success(), "{err}");
        assert_eq!(stdout(&o), "true");
        assert!(!err.contains("building g"), "{err}");
    }
}
