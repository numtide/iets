//! Import from derivation, against the fixture's daemon.
#![cfg(unix)]

mod e2e;
mod hermetic;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use e2e::classic::{Checks, Farm, show};
use e2e::{Store, ok, stderr, stdout};

/// A derivation named `NAME` whose builder runs `SCRIPT`. A script must end
/// in a shell builtin: bash execs a last program, which closes its output
/// before it exits, and the daemon then kills the builder (signal 9, about
/// one run in a hundred).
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
  type = builtins.readFileType "${drv "type" "mkdir $out; true"}";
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
    let o = eval(
        &s,
        &["--builder", "unix:///nonexistent/socket", "import.nix"],
    );
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(3), "{err}");
    assert!(err.contains("/nonexistent/socket"), "{err}");

    let url = format!("unix://{}", s.socket().display());
    let o = eval(&s, &["--builder", &url, "import.nix"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "3");
}

/// Without the tracing cache the ATerm is not kept. An import renders the
/// ones it uploads from the attrs again, with what each `__toString` gave
/// the first time: it does not run again, so its `trace` prints once per
/// derivation, as in Nix. Structured attrs and a dependency made by the same
/// evaluation go up too.
#[test]
fn an_import_renders_the_aterms_it_uploads() {
    let s = store!();
    fixture(&s);
    s.write(
        "source.nix",
        r#"let
  tagged = { __toString = _: builtins.trace "to-string ran" "tagged"; };
  dep = derivation {
    name = "sa-dep";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    __structuredAttrs = true;
    note = { a = [ 1 "x" ]; b = tagged; };
    nonce = "@NONCE@";
    args = [ "-c" "source $NIX_ATTRS_SH_FILE; echo dep > \${outputs[out]}" ];
  };
  top = derivation {
    name = "sa-top.nix";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    tag = tagged;
    inherit dep;
    nonce = "@NONCE@";
    args = [ "-c" "printf '\"%s\"' \"$tag\" > $out" ];
  };
in import top
"#,
    );
    let o = eval(&s, &["--workers", "1", "--no-tracing-cache", "source.nix"]);
    let err = stderr(&o);
    assert!(o.status.success(), "{err}");
    assert_eq!(stdout(&o).trim_end(), r#""tagged""#);
    assert_eq!(err.matches("to-string ran").count(), 2, "{err}");
}

/// `__json` goes to no `env` entry, so what its `__toString` gave is kept
/// apart. A `.drv` this run made reads from the attrs it was made of.
#[test]
fn a_json_attr_and_a_drv_file_render_again() {
    let s = store!();
    fixture(&s);
    s.write(
        "json.nix",
        r#"let
  tagged = { __toString = _: builtins.trace "json ran" ''{"a":1}''; };
  top = derivation {
    name = "json-top.nix";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    __json = tagged;
    nonce = "@NONCE@";
    args = [ "-c" "source $NIX_ATTRS_SH_FILE; echo '{ a = 1; }' > \${outputs[out]}" ];
  };
  plain = derivation {
    name = "plain";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    nonce = "@NONCE@";
  };
in {
  text = builtins.substring 0 6 (builtins.readFile plain.drvPath);
  value = (import top).a;
}
"#,
    );
    let o = eval(
        &s,
        &["--workers", "1", "--no-tracing-cache", "--json", "json.nix"],
    );
    let err = stderr(&o);
    assert!(o.status.success(), "{err}");
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["text"], "Derive");
    assert_eq!(v["value"], 1);
    assert_eq!(err.matches("json ran").count(), 1, "{err}");
}

/// `--readonly-mode` writes to no store, so an import is not built, as Nix
/// refuses it. An output that is there is read.
#[test]
fn readonly_mode_builds_no_import() {
    let s = store!();
    fixture(&s);
    s.write(
        "import.nix",
        r#"import (import ./drv.nix "readonly.nix" "echo 5 > $out")"#,
    );
    let ro = ["--readonly-mode", "--no-tracing-cache", "import.nix"];
    let o = eval(&s, &ro);
    let err = stderr(&o);
    assert!(!o.status.success(), "{err}");
    assert!(err.contains("readonly.nix.drv"), "{err}");
    assert!(!err.contains("building readonly.nix"), "{err}");

    let o = eval(&s, &["import.nix"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let o = eval(&s, &ro);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "5");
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
  # three paths of the closure: one a file names, one a link leads to, and
  # one nothing reads
  named = drv "named.nix" "echo 5 > $out";
  target = drv "target.nix" "echo 7 > $out";
  unread = drv "unread" "echo unread > $out";
  # a directory behind a link: a file in it keeps the path it was named by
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
    let cold = run(&["--no-tracing-cache"]);
    assert!(cold.status.success(), "{}", stderr(&cold));
    let v: serde_json::Value = serde_json::from_slice(&cold.stdout).unwrap();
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
    let out = v["path"].as_str().unwrap();
    assert!(!Path::new(out).exists(), "the output stays on the builder");
    assert!(b.real(out).exists());
    let cached = s.dir().join("cache/iets/outputs");
    let entries = e2e::ls(&cached);
    let entries: Vec<_> = entries.iter().filter(|n| n.len() == 64).collect();
    let n = entries.len();
    assert_eq!(n, 4, "the output and the three paths that were read");

    // the real nix gives the same value
    let real = ok(s
        .nix("nix-instantiate")
        .args(["--eval", "--strict", "--json", "--read-write-mode"])
        .arg("far.nix"));
    let real: serde_json::Value = serde_json::from_slice(&real.stdout).unwrap();
    assert_eq!(v, real);

    let again = run(&["--no-tracing-cache"]);
    assert_eq!(again.stdout, cold.stdout, "{}", stderr(&again));
    assert!(
        !stderr(&again).contains("copying path"),
        "{}",
        stderr(&again)
    );

    // a cache hit does not need the copy
    let first = run(&["--timings"]);
    assert_eq!(first.stdout, cold.stdout, "{}", stderr(&first));
    fs::remove_dir_all(&cached).unwrap();
    let hit = run(&["--timings"]);
    assert_eq!(hit.stdout, cold.stdout);
    assert!(stderr(&hit).contains("cache: hit"), "{}", stderr(&hit));
}

/// A pure evaluation reads the closure of a copied output, also where the
/// local store has part of it.
#[cfg(target_os = "linux")]
#[test]
fn a_pure_evaluation_reads_the_closure_of_a_copied_output() {
    let s = store!();
    let b = s.builder("purefar", &[]);
    s.write(
        "pure/drv.nix",
        &DRV.replace("  PATH = (import ./pkgs/env.nix).path;\n", ""),
    );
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
    let o = run();
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "5");

    // and in the local store too
    let dep = ok(s.nix("nix-build").args(["--no-out-link", "pure/dep.nix"]));
    assert!(Path::new(stdout(&dep).trim()).exists());
    fs::remove_dir_all(s.dir().join("cache/iets/outputs")).unwrap();
    let o = run();
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "5");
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
    assert!(o.status.success(), "{}", stderr(&o));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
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

/// Two packages named by an import. `@TAG@` keeps each command's imports
/// apart.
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
    let o = eval(&s, &["--workers", "4", "--no-tracing-cache", "unasked.nix"]);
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
        let o = eval(&s, &["--workers", "4", "--no-tracing-cache", "any.nix"]);
        let err = stderr(&o);
        assert!(o.status.success(), "{err}");
        assert_eq!(stdout(&o), "true");
        assert!(!err.contains("building g"), "{err}");
    }
}
