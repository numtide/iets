//! The native command line: help and version on stdout with exit 0, a bad
//! command line on stderr with exit 2 and never the whole usage.

use iets_e2e::hermetic;

use hermetic::{Iets, bin, stderr, stdout};
use iets::store::hash::{HashAlgo, hash_bytes};

use iets::sys::path_to_internal;
use rstest::rstest;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
#[cfg(unix)]
use std::process::Stdio;
use std::process::{Command, Output};
use std::{env, fs};
use tempfile::tempdir;

fn run(bin: &Iets, args: &[&str]) -> Output {
    bin.cmd().args(args).output().expect("run iets")
}

fn run_complete(mut c: Command, words: &[&str]) -> String {
    let o = c.arg("__complete").args(words).output().expect("run iets");
    assert_eq!(o.status.code(), Some(0), "{words:?}: {}", stderr(&o));
    assert!(o.stderr.is_empty(), "{words:?}: {}", stderr(&o));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[rstest]
#[case("1", "0")]
#[case("8", "0")]
#[case("2", "4096")]
fn eval_jobs_reports_each_derivation_definition(
    bin: Iets,
    #[case] workers: &str,
    #[case] memory: &str,
) {
    let d = tempdir().unwrap();
    let file = d.path().join("jobs.nix");
    let store = d.path().join("store");
    fs::create_dir(&store).unwrap();
    let store_dir = String::from_utf8(path_to_internal(&store)).unwrap();
    fs::write(
        &file,
        concat!(
            "let\n",
            "  left = derivation { name = \"same\"; system = \"x\"; builder = \"/bin/sh\"; };\n",
            "  right = derivation { name = \"same\"; system = \"x\"; builder = \"/bin/sh\"; };\n",
            "in { a = left; b = right; c = left;\n",
            "  d = left // { drvPath = { outPath = left.drvPath; }; };\n",
            "  e = right // { drvPath = { __toString = _: builtins.trace \"coercing e\" right.drvPath; }; };\n",
            "  f = left // { drvPath = builtins.unsafeDiscardStringContext left.drvPath; };\n",
            "  g = import left.drvPath; }\n",
        ),
    )
    .unwrap();
    let seed = bin
        .cmd()
        .env("NIX_STORE_DIR", &store_dir)
        .args(["eval", "--impure", "--no-cache", "--dump-drvs"])
        .arg(&store)
        .args(["-A", "a.drvPath"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(seed.status.success(), "{}", stderr(&seed));
    let o = bin
        .cmd()
        .env("NIX_STORE_DIR", &store_dir)
        .args([
            "eval-jobs",
            "--quiet",
            "--no-tracing-cache",
            "--max-memory-size",
            memory,
            "--impure",
            "--no-instantiate",
            "--provenance",
            "--workers",
            workers,
        ])
        .arg(&file)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stderr(&o).matches("trace: coercing e").count(), 1);
    let mut rows: Vec<serde_json::Value> = stdout(&o)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    rows.sort_by(|a, b| a["attr"].as_str().cmp(&b["attr"].as_str()));
    assert_eq!(rows.len(), 7);
    for (row, attr) in rows[5..].iter().zip(["f", "g"]) {
        assert_eq!(row["attr"], attr);
        assert_eq!(row["drvPath"], rows[0]["drvPath"]);
        assert!(row.get("pos").is_none());
    }
    for (row, (attr, line, col)) in rows.iter().zip([
        ("a", 2, 23),
        ("b", 3, 24),
        ("c", 2, 23),
        ("d", 2, 23),
        ("e", 3, 24),
    ]) {
        assert_eq!(row["attr"], attr);
        assert_eq!(row["drvPath"], rows[0]["drvPath"]);
        assert_eq!(
            row["pos"],
            format!(
                "{}:{line}:{col}",
                String::from_utf8(path_to_internal(&file)).unwrap()
            )
        );
    }
}

#[rstest]
fn help_and_version_go_to_stdout(bin: Iets) {
    for args in [
        &["--help"][..],
        &["-h"],
        &["help"],
        &["help", "eval"],
        &["eval", "--help"],
        &["build", "-h"],
        &["run", "--help"],
        &["run", "-s", "MODE", "--", "-h"],
        &["search", "--impure", "--help"],
        &["cache", "gc", "--help"],
        &["lint", "--help"],
        &["version"],
        &["--version"],
    ] {
        let o = run(&bin, args);
        assert_eq!(o.status.code(), Some(0), "{args:?}");
        assert!(o.stderr.is_empty(), "{args:?}: {}", stderr(&o));
        assert!(!o.stdout.is_empty(), "{args:?}");
    }
    let o = run(&bin, &["--help"]);
    assert!(stdout(&o).contains("  eval-jobs "));
    let o = run(&bin, &["eval", "--help"]);
    assert!(stdout(&o).starts_with("usage: iets eval "));
    assert!(stdout(&o).contains("--strict"));
    let v = stdout(&run(&bin, &["--version"]));
    assert_eq!(v.trim_end(), format!("iets {}", env!("CARGO_PKG_VERSION")));
}

#[rstest]
#[case(&["run", "--argstr", "x", "-h", "--expr", "{x}: throw x"], "error: -h")]
#[case(&["build", "--no-build", "--argstr", "x", "--help", "-E", "{x}: throw x"], "error: --help")]
#[case(&["search", "--exclude", "-h", "--expr", "throw \"searched\"", "^"], "error: searched")]
#[case(&["cache", "gc", "--ttl", "--help"], "--ttl wants a number of days, got '--help'")]
fn help_as_an_option_value_does_not_request_help(
    bin: Iets,
    #[case] args: &[&str],
    #[case] want: &str,
) {
    let out = run(&bin, args);
    assert!(!out.status.success(), "{args:?}: {}", stdout(&out));
    assert!(stderr(&out).contains(want), "{args:?}: {}", stderr(&out));
}

#[rstest]
fn native_commands_warn_once_and_continue_for_ignored_features(
    bin: Iets,
    #[values("", "experimental-features = git-hashing")] conf: &str,
) {
    for args in [
        &["search", "--expr", "{}", "--json", "^"][..],
        &["run", "--expr", r#"throw "reached run""#],
    ] {
        let o = bin
            .cmd()
            .env("NIX_CONFIG", conf)
            .args(args)
            .args(["--extra-experimental-features", "git-hashing"])
            .output()
            .unwrap();
        let err = stderr(&o);
        assert_eq!(
            err.matches("experimental feature 'git-hashing' is ignored")
                .count(),
            1,
            "{err}"
        );
        if args[0] == "search" {
            assert!(o.status.success(), "{err}");
            assert_eq!(stdout(&o).trim(), "{}");
        } else {
            assert!(err.contains("reached run"), "{err}");
        }
    }
}

#[rstest]
fn run_shares_arguments_between_selection_and_the_final_call(bin: Iets) {
    let expr = "{x}: builtins.seq x { a = {x}: builtins.seq x (throw \"selected\"); }";
    let out = run(
        &bin,
        &[
            "run",
            "--arg",
            "x",
            "builtins.trace \"forced\" 1",
            "--expr",
            expr,
            "a",
        ],
    );
    let err = stderr(&out);
    assert!(err.contains("error: selected"), "{err}");
    assert_eq!(err.matches("trace: forced").count(), 1, "{err}");
}

#[rstest]
fn program_flags_do_not_change_run_diagnostics(bin: Iets) {
    for args in [
        &[
            "run",
            "--expr",
            "{}",
            ".",
            "--",
            "--log-format",
            "internal-json",
        ][..],
        &[
            "run",
            "--expr",
            "{}",
            "-s",
            "MODE",
            "--log-format",
            "internal-json",
        ],
    ] {
        let out = run(&bin, args);
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).starts_with("error: "), "{}", stderr(&out));
    }
}

#[rstest]
#[case::unsupported(
    "import (derivation { name = \"d\"; system = \"x\"; builder = \"b\"; })",
    3
)]
#[case::other("throw \"x\"", 1)]
fn an_unsupported_construct_has_its_own_exit_code(
    bin: Iets,
    #[case] expr: &str,
    #[case] code: i32,
) {
    let o = run(&bin, &["eval", "-E", expr]);
    assert_eq!(o.status.code(), Some(code), "{}", stderr(&o));
}

#[rstest]
#[case::unknown(&["bogus"], "error: unknown command 'bogus'\n")]
#[case::typo(&["buidl"], "error: unknown command 'buidl'\ndid you mean 'build'?\n")]
#[case::typo_with_args(&["serach", "^"], "did you mean 'search'?")]
#[case::classic_typo(&["nix-instantate", "--eval", "-E", "1"], "did you mean 'nix-instantiate'?")]
#[case::flag_typo(
    &["eval", "--stirct", "-E", "1"],
    "error: unknown flag '--stirct'\ndid you mean '--strict'?\nrun 'iets eval --help' for the flags\n"
)]
#[case::zero_workers(&["eval", "--workers", "0", "-E", "1"], "--workers wants a number >= 1, got '0'")]
#[case::no_expr(&["eval", "-E"], "error: -E needs an expression\n")]
#[case::expr_and_file(&["eval", "-E", "1", "x.nix"], "-E and FILE cannot be combined")]
#[case::build_nothing(&["build"], "nothing to evaluate")]
#[case::build_flag(&["build", "--what"], "unknown flag '--what'")]
#[case::subcommand_typo(&["cache", "dunp"], "did you mean 'dump'?")]
fn a_bad_command_line_names_the_problem(bin: Iets, #[case] args: &[&str], #[case] want: &str) {
    let o = run(&bin, args);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(o.stdout.is_empty());
    assert!(err.contains(want), "{err}");
    assert!(
        !err.contains("usage:") && !err.contains("falling back"),
        "{err}"
    );
}

/// What the system says for a path that is not there.
const NO_SUCH_FILE: &str = if cfg!(windows) {
    "The system cannot find the path specified."
} else {
    "No such file or directory"
};

/// `-f FILE` is the positional FILE in the native namespace; under a classic
/// name the argv stays Nix's, where `nix-eval-jobs` has no `-f`.
#[rstest]
fn dash_f_names_the_file_in_the_native_namespace(bin: Iets) {
    for args in [
        &["eval", "-f", "/nonexistent/missing.nix"][..],
        &["eval", "--file", "/nonexistent/missing.nix"],
        &["build", "-f", "/nonexistent/missing.nix"],
        &["prefetch", "-f", "/nonexistent/missing.nix"],
        &["eval-jobs", "-f", "/nonexistent/missing.nix"],
    ] {
        let err = stderr(&run(&bin, args));
        assert!(err.contains(NO_SUCH_FILE), "{args:?}: {err}");
    }
    let o = run(&bin, &["nix-eval-jobs", "-f", "/nonexistent/missing.nix"]);
    let err = stderr(&o);
    assert!(err.contains("unknown flag '-f'"), "{err}");
    assert_eq!(o.status.code(), Some(1), "{err}");
}

#[rstest]
fn io_errors_read_like_strerror(bin: Iets) {
    let o = run(&bin, &["eval", "/nonexistent/missing.nix"]);
    let err = stderr(&o);
    assert!(err.contains(NO_SUCH_FILE), "{err}");
    assert!(!err.contains("os error"), "{err}");
}

#[rstest]
fn completion_asks_the_binary_and_ignores_settings(bin: Iets) {
    let conf = tempdir().unwrap();
    fs::create_dir_all(conf.path().join("iets")).unwrap();
    fs::write(conf.path().join("iets/iets.toml"), "this is = not [valid\n").unwrap();
    let complete = |words: &[&str]| {
        let mut c = bin.cmd();
        c.env("XDG_CONFIG_HOME", conf.path());
        run_complete(c, words)
    };
    let out = complete(&["bu"]);
    assert!(out.starts_with("build\t"), "{out}");
    assert!(out.ends_with("\n:4\n"), "{out}");
    assert_eq!(complete(&["eval", "--arg", "n", ""]), ":4\n");
    assert_eq!(complete(&["eval", "-f", ""]), ":0\n");
    assert!(complete(&["cache", ""]).starts_with("gc\t"));

    for shell in ["bash", "zsh", "fish", "nushell", "elvish", "powershell"] {
        let o = run(&bin, &["completion", shell]);
        assert_eq!(o.status.code(), Some(0), "{shell}");
        assert!(stdout(&o).contains("__complete"), "{shell}");
    }
    let o = run(&bin, &["completion", "ksh"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("unknown subcommand \'ksh\'"));
}

#[rstest]
fn a_flake_fragment_completes_to_the_outputs_attribute_names(bin: Iets) {
    let d = tempdir().unwrap();
    // a bare word completes under `packages.<this build's system>`
    let mut sys: Vec<&str> = vec![
        "x86_64-linux",
        "aarch64-linux",
        "x86_64-darwin",
        "aarch64-darwin",
        "x86_64-windows",
        "aarch64-windows",
    ];
    let host = iets::config::DEFAULT_SYSTEM;
    if !sys.contains(&host) {
        sys.push(host);
    }
    let pkgs: String = sys
        .iter()
        .map(|s| format!("{s} = {{ hello = 1; help = 2; other = 3; \"a.b\" = 4; }}; "))
        .collect();
    fs::write(
        d.path().join("flake.nix"),
        format!("{{ outputs = _: {{ packages = {{ {pkgs} }}; lib.answer = 42; }}; }}"),
    )
    .unwrap();
    let complete = |word: &str| {
        let mut c = bin.cmd();
        c.current_dir(d.path());
        run_complete(c, &["eval", word])
    };
    // the package prefix is implied, and no space follows: not the end
    assert_eq!(complete(".#he"), ".#hello\n.#help\n:6\n");
    // an explicit path is completed from the root, name by name
    let mut systems = sys.clone();
    systems.sort();
    let want: String = systems
        .iter()
        .map(|s| format!(".#packages.{s}\n"))
        .collect();
    assert_eq!(complete(".#packages."), format!("{want}:6\n"));
    assert_eq!(complete(".#.lib.an"), ".#.lib.answer\n:6\n");
    assert_eq!(complete(".#pack"), ".#packages\n:6\n");
    // nothing matches, or the flake is not there: no candidates, no noise
    assert_eq!(complete(".#zzz"), ":6\n");
    assert_eq!(complete("/nonexistent#a"), ":6\n");
}

/// A shell completes `nix build .#he` by running it with NIX_GET_COMPLETIONS.
#[cfg(unix)]
#[rstest]
fn a_completion_request_for_nix_never_runs_the_command(bin: Iets) {
    let d = tempdir().unwrap();
    let system = iets::config::DEFAULT_SYSTEM;
    fs::write(
        d.path().join("flake.nix"),
        format!(
            "{{ outputs = _: {{ \
             packages.{system} = {{ hello = 1; help = 2; \"he\\nodd\" = 5; }}; \
             devShells.{system}.hero = 3; apps.{system}.heap = 4; }}; }}"
        ),
    )
    .unwrap();
    let real = d.path().join("bin");
    fs::create_dir(&real).unwrap();
    let nix = real.join("nix");
    fs::write(&nix, "#!/bin/sh\necho \"real $NIX_GET_COMPLETIONS $*\"\n").unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    let conf = d.path().join("conf/iets");
    fs::create_dir_all(&conf).unwrap();
    let settings = |text: &str| fs::write(conf.join("iets.toml"), text).unwrap();
    let command = |index: usize, words: &[&str]| {
        let mut c = bin.cmd();
        c.current_dir(d.path())
            .env("XDG_CONFIG_HOME", d.path().join("conf"))
            .env("NIX_GET_COMPLETIONS", index.to_string())
            .arg("nix")
            .args(words);
        c
    };
    // completes the last of `words`
    let complete = |words: &[&str]| command(words.len(), words).output().unwrap();
    let dir = format!("nix-bin-dir = \"{}\"\n", real.display());
    settings(&dir);

    let packages = [".#hello", ".#help"];
    for (words, want) in [
        (&["build", ".#he"][..], &packages[..]),
        (&["build", "--out-link", "x", ".#a", ".#he"], &packages),
        (&["shell", "-k", "HOME", "-i", ".#he"], &packages),
        (&["path-info", ".#he"], &packages),
        (&["--impure", "develop", ".#he"], &[".#hero"]),
        (&["--option", "cores", "1", "run", ".#he"], &[".#heap"]),
        (&["run", "--", ".#he"], &[".#heap"]),
    ] {
        let o = complete(words);
        let got = stdout(&o);
        let mut lines = got.lines().map(str::trim_end);
        assert_eq!(
            lines.next(),
            Some("attrs"),
            "{words:?}: {got}{}",
            stderr(&o)
        );
        let got: Vec<&str> = lines.collect();
        for name in want {
            assert!(got.contains(name), "{words:?}: {got:?}");
        }
        // a name with a newline would be two candidates
        let whole = got.iter().all(|n| n.starts_with(".#"));
        assert!(whole, "{words:?}: {got:?}");
        let shell = got.contains(&".#hero");
        assert_eq!(shell, want.contains(&".#hero"), "{words:?}: {got:?}");
    }
    // the real Nix knows its subcommands, its flags and the flake registry,
    // and what a word is that is not an installable
    for words in [
        &["bui"][..],
        &["build", "--no"],
        &["build", ".#zzz"],
        &["build", "--out-link", ".#he"],
        &["build", "--file", "x.nix", ".#he"],
        &["build", "--unknown", ".#he"],
        &["run", ".#heap", "--", ".#he"],
        &["develop", "-c", "echo", ".#he"],
        &["flake", "show", ".#he"],
    ] {
        let o = complete(words);
        let want = format!("real {} {}", words.len(), words.join(" "));
        assert_eq!(stdout(&o), want, "{}", stderr(&o));
    }
    // the words after the cursor count too
    let o = command(2, &["build", ".#he", "--no-link"])
        .output()
        .unwrap();
    assert!(stdout(&o).starts_with("attrs\n"), "{}", stdout(&o));
    let o = command(2, &["build", ".#he", "--file", "flake.nix"])
        .output()
        .unwrap();
    assert_eq!(stdout(&o), "real 2 build .#he --file flake.nix");

    settings(&format!("{dir}nix-fallback = \"always\"\n"));
    assert_eq!(stdout(&complete(&["build", ".#he"])), "real 2 build .#he");
    // a lookup that finds nothing leaves the settings and the log alone
    settings(&format!("{dir}nix-fallback = \"never\"\n"));
    let o = complete(&["build", ".#zzz"]);
    assert_eq!((o.status.code(), stdout(&o).as_str()), (Some(1), ""));
    assert!(
        stderr(&o).contains("nix-fallback is never"),
        "{}",
        stderr(&o)
    );
    // and a broken file does not undo the switch
    settings(&format!("{dir}bogus = 1\n"));
    let o = command(2, &["build", ".#zzz"])
        .env("IETS_NIX_BIN_DIR", &real)
        .env("IETS_NIX_FALLBACK", "never")
        .output()
        .unwrap();
    assert_eq!((o.status.code(), stdout(&o).as_str()), (Some(1), ""));
}

#[rstest]
fn a_flake_fragment_selects_as_nix_does(bin: Iets) {
    let d = tempdir().unwrap();
    let host = iets::config::DEFAULT_SYSTEM;
    // `packages` built with `//`, as a flake that adds to an imported set does
    fs::write(
        d.path().join("flake.nix"),
        format!(
            "{{ outputs = _: {{ packages.{host} = {{ hello = 1; }} // {{ extra = 2; }}; \
             legacyPackages.{host}.legacy = 3; lib.answer = 42; }}; }}"
        ),
    )
    .unwrap();
    let eval = |frag: &str| {
        let o = bin
            .cmd()
            .current_dir(d.path())
            .args(["eval", &format!(".#{frag}")])
            .output()
            .expect("run iets");
        (o.status.code(), stdout(&o).trim().to_string(), stderr(&o))
    };
    for (frag, want) in [
        ("hello", "1"),
        ("extra", "2"),
        ("legacy", "3"),
        ("lib.answer", "42"),
        (".lib.answer", "42"),
        (&format!("packages.{host}.hello"), "1"),
    ] {
        let (code, out, err) = eval(frag);
        assert_eq!((code, out.as_str()), (Some(0), want), "{frag}: {err}");
    }
    // a leading dot names the path from the root only
    let (code, _, err) = eval(".hello");
    assert_eq!(code, Some(1), "{err}");
    let (code, _, err) = eval("missing");
    assert_eq!(code, Some(1));
    assert!(
        err.contains(&format!(
            "does not provide attribute 'packages.{host}.missing', 'legacyPackages.{host}.missing' or 'missing'"
        )),
        "{err}"
    );
}

#[rstest]
fn dash_a_completes_the_attribute_names_under_its_root(bin: Iets) {
    let d = tempdir().unwrap();
    fs::write(
        d.path().join("x.nix"),
        "{ lib = { alpha = 1; beta = 2; }; pkgs = { hello = 1; }; }",
    )
    .unwrap();
    let complete = |words: &[&str]| {
        let mut c = bin.cmd();
        c.current_dir(d.path());
        run_complete(c, words)
    };
    assert_eq!(
        complete(&["eval", "-f", "x.nix", "-A", ""]),
        "lib\npkgs\n:6\n"
    );
    assert_eq!(
        complete(&["eval", "x.nix", "-A", "lib.b"]),
        "lib.beta\n:6\n"
    );
    assert_eq!(
        complete(&["eval", "-E", "{ a = 1; ab = 2; }", "--attr", "a"]),
        "a\nab\n:6\n"
    );
    // no root to select from, and a root that is not there: nothing, not files
    assert_eq!(complete(&["eval", "-A", "a"]), ":4\n");
    assert_eq!(complete(&["eval", "-f", "nope.nix", "-A", "a"]), ":6\n");
}

// the hermetic env waits for every completion, so only this tests the budget
#[cfg(unix)]
mod budget {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::thread;
    use std::time::{Duration, Instant};

    /// A FIFO that nothing writes to: only the budget can end the evaluation.
    #[rstest]
    fn a_completion_that_evaluates_stops_at_its_budget(bin: Iets) {
        let d = tempdir().unwrap();
        let fifo = d.path().join("x.nix");
        let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c is a valid C string
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "fifo");
        let complete = |ms: &str| {
            let mut c = bin.cmd();
            c.current_dir(d.path()).env("IETS_COMPLETE_MS", ms);
            run_complete(c, &["eval", "-f", "x.nix", "-A", ""])
        };

        let start = Instant::now();
        assert_eq!(complete("100"), ":6\n");
        assert!(start.elapsed() >= Duration::from_millis(100));

        // with a writer and no budget, the file is read
        let feed = thread::spawn(move || fs::write(fifo, "{ lib = 1; }").expect("feed"));
        assert_eq!(complete("0"), "lib\n:6\n");
        feed.join().unwrap();
    }
}

/// A flake with checks `a` and `b` under `dir`.
fn two_checks(dir: &Path) {
    fs::create_dir_all(dir).expect("create the flake directory");
    fs::write(
        dir.join("flake.nix"),
        r#"{ outputs = _: let
  mk = n: derivation {
    name = n;
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "echo ${n} > $out" ];
  };
in { checks.x86_64-linux = { a = mk "a"; b = mk "b"; }; }; }"#,
    )
    .expect("write flake.nix");
    fs::write(
        dir.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    )
    .expect("write flake.lock");
}

/// `iets build` with a dead builder. The evaluation comes first, so
/// `--timings` still says what it found.
fn build_unreachable(
    bin: &Iets,
    dir: &Path,
    cache: Option<&Path>,
    installables: &[&str],
) -> String {
    let mut c = bin.cmd();
    c.current_dir(dir)
        .args(["build", "--builder", "unix:///nonexistent", "--timings"]);
    match cache {
        Some(cache) => c.arg("--cache-dir").arg(cache),
        None => c.arg("--no-cache"),
    };
    stderr(&c.args(installables).output().expect("run iets"))
}

const A: &str = ".#checks.x86_64-linux.a";
const B: &str = ".#checks.x86_64-linux.b";

#[rstest]
fn build_evaluates_every_installable(bin: Iets) {
    let d = tempdir().unwrap();
    two_checks(d.path());
    let log = build_unreachable(&bin, d.path(), None, &[A, B]);
    assert!(log.contains("eval: 2 derivations"), "{log}");
}

/// Installables in another order are one job and one cache entry.
#[rstest]
fn build_cache_ignores_installable_order(bin: Iets) {
    let d = tempdir().unwrap();
    two_checks(&d.path().join("flake"));
    let cache = d.path().join("cache");
    let first = build_unreachable(&bin, &d.path().join("flake"), Some(&cache), &[A, B]);
    let second = build_unreachable(&bin, &d.path().join("flake"), Some(&cache), &[B, A]);
    assert!(first.contains("cache: wrote"), "{first}");
    assert!(second.contains("eval: skipped"), "{second}");
}

/// macOS starts a worker under the classic name of its collector.
#[cfg(unix)]
#[rstest]
fn a_worker_ignores_the_classic_name_it_was_started_as(bin: Iets) {
    let o = bin
        .cmd()
        .arg0("nix-eval-jobs")
        .args([
            "eval-jobs",
            "--worker",
            "--",
            "--no-instantiate",
            "-E",
            "{ }",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run iets");
    assert!(o.status.success(), "{}", stderr(&o));
}

#[rstest]
fn eval_json_forces_without_strict(bin: Iets) {
    let o = run(&bin, &["eval", "--json", "--expr", "{ a = [ (1 + 1) ]; }"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), r#"{"a":[2]}"#);
}

/// Nix's currentSystem is the host's unless `system` says otherwise.
#[rstest]
fn current_system_is_the_hosts(bin: Iets) {
    let os = match env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let want = format!("\"{}-{os}\"\n", env::consts::ARCH);
    let o = run(
        &bin,
        &["eval", "--impure", "--expr", "builtins.currentSystem"],
    );
    assert_eq!(o.stdout, want.as_bytes(), "{}", stderr(&o));
}

#[cfg(target_os = "linux")]
#[rstest]
#[case::version(&["version"])]
#[case::parse(&["parse", "multi.nix"])]
#[case::help(&["--help"])]
#[case::lint_list(&["lint", "list"])]
fn a_full_stdout_is_an_error(bin: Iets, #[case] args: &[&str]) {
    let d = tempdir().unwrap();
    fs::write(d.path().join("multi.nix"), "{ }").unwrap();
    let full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let o = bin
        .cmd()
        .current_dir(d.path())
        .args(args)
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    let err = stderr(&o);
    assert!(err.contains("No space left on device"), "{err}");
}

#[rstest]
fn a_bad_config_stops_only_what_reads_a_setting(bin: Iets) {
    let conf = tempdir().unwrap();
    fs::create_dir_all(conf.path().join("iets")).unwrap();
    fs::write(conf.path().join("iets/iets.toml"), "bogus = 1\n").unwrap();
    let run = |a: &[&str]| {
        bin.cmd()
            .env("XDG_CONFIG_HOME", conf.path())
            .args(a)
            .output()
            .unwrap()
    };
    for (a, want) in [
        (&["version"][..], 0),
        (&["--help"], 0),
        (&["eval", "-E", "1"], 1),
    ] {
        let o = run(a);
        assert_eq!(o.status.code(), Some(want), "{a:?}: {}", stderr(&o));
    }
    // the log format is read first, so an early error is a record
    let o = run(&["eval", "--log-format", "internal-json", "-E", "1"]);
    assert!(stderr(&o).starts_with("@nix "), "{}", stderr(&o));
}

#[rstest]
fn eval_says_what_it_does_not_support(bin: Iets) {
    let o = run(&bin, &["eval", "--expr", "builtins.fetchMercurial ./."]);
    assert_eq!(o.status.code(), Some(3));
    assert!(stderr(&o).contains("fall back to Nix"), "{}", stderr(&o));
}

#[rstest]
#[case::registry(
    "nixpkgs#lib.version",
    "flake registry references (nixpkgs#…) are not supported"
)]
#[case::github("github:NixOS/nixpkgs#lib.version", "only local paths are supported")]
fn eval_says_which_flake_refs_it_does_not_support(bin: Iets, #[case] r: &str, #[case] want: &str) {
    let o = run(&bin, &["eval", r]);
    assert_eq!(o.status.code(), Some(3));
    assert!(stderr(&o).contains(want), "{}", stderr(&o));
}

/// Every `-A` prints, in order, from one evaluation of the input
/// (nix-instantiate --eval).
#[rstest]
fn eval_prints_every_attr(bin: Iets) {
    let e = r#"builtins.trace "root" { a = 1; b = 2; c = throw "boom"; }"#;
    let o = run(&bin, &["eval", "-E", e, "-A", "b", "-A", "a"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(o.stdout, "2\n1\n".as_bytes());
    assert_eq!(stderr(&o).matches("trace: root").count(), 1);
    // what came before the failing one is out already
    let o = run(&bin, &["eval", "-E", e, "-A", "a", "-A", "c", "-A", "b"]);
    assert!(!o.status.success());
    assert_eq!(o.stdout, "1\n".as_bytes());
}

#[rstest]
fn conditional_set_calls_use_the_actual_helper_and_keys(bin: Iets) {
    let src = r#"let
      optional = c: a: if c then a else {};
      different = c: a: if c then { value = 9; } else a;
      keys = builtins.mapAttrs (_: _: throw "membership forced a member")
        (builtins.fromJSON ''{"present":1}'');
    in builtins.seq (keys ? prepare) [
      (optional (keys ? present) { value = 4; }).value
      (builtins.attrNames (optional (keys ? missing) { value = throw "unused"; }))
      (different (keys ? present) { value = 6; }).value
    ]"#;
    let o = run(&bin, &["eval", "--no-cache", "--json", "-E", src]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "[4,[],9]");
}

#[rstest]
fn conditional_set_calls_preserve_local_demand(bin: Iets, #[values("1", "8")] workers: &str) {
    // Forcing the field through an alias leaves the local holding a boxed value.
    let src = r#"let
      optional = c: value: if c then value else {};
      run = keys:
        let alias = { field = keys; };
        in builtins.seq alias.field (
          builtins.seq (optional (keys ? wanted) { ok = 1; })
            (builtins.trace { probe = keys; } true));
    in run (builtins.mapAttrs (_: _: 1) { wanted = 1; })"#;
    let run_expr = |expr: &str| {
        run(
            &bin,
            &["eval", "--no-cache", "--workers", workers, "-E", expr],
        )
    };
    let ordinary = run_expr(&src.replace("else {}", "else builtins.seq null {}"));
    let optional = run_expr(src);
    assert!(ordinary.status.success(), "{}", stderr(&ordinary));
    assert!(optional.status.success(), "{}", stderr(&optional));
    assert_eq!(stdout(&optional), "true");
    assert_eq!(stderr(&optional), stderr(&ordinary));

    let src = src.replace(
        "builtins.trace { probe = keys; } true",
        "builtins.toString { probe = keys; }",
    );
    let ordinary = run_expr(&src.replace("else {}", "else builtins.seq null {}"));
    let optional = run_expr(&src);
    let message = |o: &Output| {
        stderr(o)
            .lines()
            .find(|s| s.contains("error:"))
            .unwrap()
            .to_owned()
    };
    assert_eq!(optional.status.code(), Some(1));
    assert_eq!(ordinary.status.code(), Some(1));
    assert_eq!(message(&optional), message(&ordinary));
}

#[rstest]
fn dynamic_selection_preserves_name_and_value_effect_order(
    bin: Iets,
    #[values("a", "revCount")] field: &str,
    #[values("1", "4", "8")] workers: &str,
) {
    let src = format!(
        r#"({{ {field} = builtins.trace "VALUE" {{ b = 42; }}; }}).{field}.${{builtins.trace "NAME" "b"}}"#
    );
    let o = run(
        &bin,
        &["eval", "--no-cache", "--workers", workers, "-E", &src],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "42");
    assert_eq!(stderr(&o), "trace: NAME\ntrace: VALUE\n");
}

#[rstest]
fn json_lambda_errors_point_to_the_definition(bin: Iets) {
    let d = tempdir().unwrap();
    fs::write(d.path().join("function.nix"), "# definition\n  x: x").unwrap();
    fs::write(
        d.path().join("caller.nix"),
        "let f = import ./function.nix; in { top = f; nested = [ (builtins.seq null f) ]; }",
    )
    .unwrap();
    for attr in ["top", "nested"] {
        let o = bin
            .cmd()
            .current_dir(d.path())
            .args(["eval", "--json", "-f", "caller.nix", "-A", attr])
            .output()
            .unwrap();
        let err = stderr(&o);
        assert_eq!(o.status.code(), Some(1), "{err}");
        let location = err.lines().nth(1).unwrap_or_default();
        assert!(location.ends_with("function.nix:2:3"), "{err}");
    }
}

/// `--strict` names every attribute above a failure, with one worker as
/// with several.
#[rstest]
fn a_strict_error_names_the_attributes_above_it(bin: Iets, #[values("1", "4")] workers: &str) {
    let expr = r#"{ v = { a = throw "t"; }; }"#;
    let o = run(
        &bin,
        &["eval", "--strict", "--workers", workers, "-E", expr],
    );
    let err = stderr(&o);
    for name in ["a", "v"] {
        let frame = format!("while evaluating the attribute '{name}'");
        assert!(err.contains(&frame), "{workers} workers: {err}");
    }
}

/// Each list fits; their concatenation does not.
#[rstest]
fn a_concatenation_too_long_for_a_list_is_out_of_memory(bin: Iets) {
    let expr = "let l = builtins.genList (x: x) 65536; in \
                builtins.length (builtins.concatLists (builtins.genList (_: l) 65536))";
    let o = run(&bin, &["eval", "-E", expr]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("error: out of memory"),
        "{}",
        stderr(&o)
    );
}

#[rstest]
fn workers_receive_stdin_values_verbatim(bin: Iets) {
    let d = tempdir().unwrap();
    let input = d.path().join("stdin");
    let expr = r#"{ x }: let d = derivation { name = builtins.hashString "sha256" x;
      system = "x"; builder = ":"; }; in { a = d; b = d; }"#;
    for bytes in [
        b"--iets-option".to_vec(),
        b"--max-memory-size".to_vec(),
        b"a\0z".to_vec(),
        vec![b'a'; 163840],
        vec![0xff; 163840],
    ] {
        fs::write(&input, &bytes).unwrap();
        let expected = hash_bytes(HashAlgo::Sha256, &bytes).to_base16();
        for memory in ["0", "1"] {
            let out = hermetic::ok(
                bin.cmd()
                    .args([
                        "eval-jobs",
                        "--workers",
                        "1",
                        "--no-instantiate",
                        "--max-memory-size",
                        memory,
                        "--arg-from-stdin",
                        "x",
                        "--expr",
                        expr,
                    ])
                    .stdin(fs::File::open(&input).unwrap()),
            );
            let rows: Vec<serde_json::Value> = stdout(&out)
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|r| r["name"] == expected));
            #[cfg(target_os = "linux")]
            if memory == "1" {
                assert!(stderr(&out).contains("3 worker processes spawned"));
            }
        }
    }
}

#[rstest]
fn framed_worker_keeps_a_global_option_name_as_a_value(bin: Iets) {
    let d = tempdir().unwrap();
    let input = d.path().join("stdin");
    let expr = r#"{ x }: assert x == "--iets-option"; { good = null; }"#;
    let args = serde_json::json!([
        "--iets-option",
        "workers",
        "1",
        "--",
        "--no-instantiate",
        "--argstr",
        "x",
        "--iets-option",
        "--expr",
        expr
    ]);
    fs::write(&input, format!("{args}\ndo []\nexit\n")).unwrap();
    let out = hermetic::ok(
        bin.cmd()
            .args(["eval-jobs", "--worker", "--worker-args-from-pipe"])
            .stdin(fs::File::open(&input).unwrap()),
    );
    assert!(
        stdout(&out)
            .lines()
            .any(|line| line.contains(r#""attrs":["good"]"#))
    );
}

#[rstest]
fn eval_apply_transforms_value_and_keys_cache(bin: Iets) {
    let cache = tempdir().unwrap();
    let eval = |args: &[&str]| {
        let mut c = bin.cmd();
        c.args(["eval", "--cache-dir"]).arg(cache.path()).args(args);
        c.output().unwrap()
    };
    let o = eval(&["--expr", "1"]);
    assert_eq!(stdout(&o), "1", "{}", stderr(&o));
    let o = eval(&["--expr", "1", "--apply", "x: x + 1"]);
    assert_eq!(stdout(&o), "2", "{}", stderr(&o));
    let o = eval(&["--expr", "1", "--apply", "x: x + 2"]);
    assert_eq!(stdout(&o), "3", "{}", stderr(&o));
    // repeated --apply: last wins, as in nix eval
    let o = eval(&["--expr", "1", "--apply", "x: x + 1", "--apply", "x: x * 10"]);
    assert_eq!(stdout(&o), "10", "{}", stderr(&o));
    let o = eval(&[
        "--json",
        "--expr",
        "{ a = throw \"lazy\"; b = 2; }",
        "--apply",
        "builtins.attrNames",
    ]);
    assert_eq!(stdout(&o), r#"["a","b"]"#, "{}", stderr(&o));
    let o = eval(&["--raw", "--expr", "1", "--apply", "x: toString (x + 1)"]);
    assert_eq!(o.stdout, b"2", "{}", stderr(&o));
    // top-level error is forced before applying EXPR
    let o = eval(&["--expr", r#"throw "boom""#, "--apply", "_: 42"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("boom"), "{}", stderr(&o));
    let o = eval(&["--expr", "1", "--apply", "42"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("not a function"), "{}", stderr(&o));
}
