//! What iets leaves to the real Nix in classic mode, the fetchers,
//! and the edges of a run: a full stdout and a bad iets.toml.
#![cfg(unix)]

use iets_e2e::{e2e, store};

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use e2e::classic::{Both, Checks, Farm, NAMES, show};
use e2e::{Store, ok, resolved, stderr, stdout};
use sha2::{Digest, Sha256};

/// `UPDATE_NIX_SETTINGS=1` writes `crates/core/src/config/nix.rs`, on Linux. The Nix on
/// `PATH` is the pinned one in the flake check only, so this runs there.
#[test]
fn the_settings_are_those_of_nix() {
    let update = env::var_os("UPDATE_NIX_SETTINGS").is_some();
    if !update && env::var_os("IETS_TEST_E2E").is_none() {
        return;
    }
    let nix = |args: &[&str]| -> serde_json::Value {
        // the sandbox of the flake check has no nix.conf to enable it
        let out = Command::new(resolved("nix"))
            .args(args)
            .env("NIX_CONFIG", "extra-experimental-features = nix-command")
            .output()
            .unwrap();
        assert!(out.status.success(), "nix {args:?}: {}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let flags = nix(&["__dump-cli"])["args"]["flags"].take();
    let mut rows = Vec::new();
    for (name, s) in nix(&["config", "show", "--json"]).as_object().unwrap() {
        let default = &s["defaultValue"];
        let kind = if default.is_boolean() {
            "Bool"
        } else if default.is_number() {
            "Int"
        } else if flags.get(format!("extra-{name}")).is_some() {
            "List"
        } else {
            "Other"
        };
        let aliases = s["aliases"].as_array().unwrap().iter();
        let mut aliases: Vec<String> = aliases.map(|a| a.to_string()).collect();
        aliases.sort();
        let aliases = aliases.join(", ");
        rows.push(format!("    (\"{name}\", Kind::{kind}, &[{aliases}]),\n"));
    }
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/core/src/config/nix.rs");
    if cfg!(target_os = "macos") {
        // Nix has no setting of the Linux sandbox here
        let have = fs::read_to_string(&file).unwrap();
        for row in rows {
            assert!(have.contains(&row), "{row}");
        }
    } else {
        // the one setting that Nix has on macOS only
        rows.push("    (\"darwin-log-sandbox-violations\", Kind::Bool, &[]),\n".into());
        rows.sort();
        let want = format!(
            "//! The settings of Nix on Linux and on macOS, each with its old names.\n\
             //! tests/classic_fallback.rs writes this file.\n\n\
             use super::Kind;\n\n\
             #[rustfmt::skip]\n\
             pub const SETTINGS: &[(&str, Kind, &[&str])] = &[\n{}];\n",
            rows.concat()
        );
        if update {
            fs::write(&file, &want).unwrap();
        }
        let have = fs::read_to_string(&file).unwrap();
        assert!(have == want, "{} is not what Nix says", file.display());
    }

    let settings = flags
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, f)| f["category"] == "Options to override configuration settings");
    for (name, f) in settings {
        let ours = iets::config::flag(&format!("--{name}")).map(|(_, v)| u64::from(v.is_none()));
        assert_eq!(ours, f["arity"].as_u64(), "--{name}");
    }

    // a feature of a newer Nix needs a place in one of the two lists
    let xp = nix(&["__dump-xp-features"]);
    let mut theirs: Vec<&str> = xp.as_object().unwrap().keys().map(String::as_str).collect();
    theirs.sort();
    let (on, left) = (
        iets::config::EXPERIMENTAL_FEATURES,
        iets::config::EXPERIMENTAL_FEATURES_LEFT_TO_NIX,
    );
    let mut ours: Vec<&str> = on.iter().chain(left).copied().collect();
    ours.sort();
    assert_eq!(
        ours, theirs,
        "the experimental features are not those of nix"
    );
}

#[test]
fn impure_fallback_keeps_each_selected_value_once() {
    // In read-write mode the daemon also has to accept the impure .drv.
    let s = store!((
        "extra-experimental-features",
        "ca-derivations impure-derivations"
    ));
    let f = Farm::new(&s);
    let expr = r#"{ a = 42; b = (derivation {
        name = "x"; system = "x"; builder = "x"; __impure = true;
    }).drvPath; }"#;
    let mut c = Checks::default();
    for mode in ["--readonly-mode", "--read-write-mode"] {
        let b = f.both(
            "nix-instantiate",
            &["--eval", mode, "-E", expr, "-A", "a", "-A", "b"],
        );
        assert!(
            stderr(&b.ours).contains("falling back to nix-instantiate: impure derivations"),
            "{mode}: {}",
            stderr(&b.ours)
        );
        assert!(
            b.real.status.success() && b.real.stdout.starts_with(b"42\n"),
            "{mode}: {}",
            stderr(&b.real)
        );
        c.same(mode, &b);
    }
}

#[test]
fn classic_commands_delegate_store_installables() {
    let s = store!();
    let f = Farm::new(&s);
    let drv = stdout(&ok(f
        .real("nix-instantiate")
        .arg(s.pkgs().join("shell.nix"))));
    symlink(&drv, s.dir().join("shell.drv")).unwrap();
    symlink(&drv, s.dir().join("nixpkgs")).unwrap();
    symlink("shell.drv", s.dir().join("shell:link")).unwrap();
    // Both spellings resolve to the derivation on disk. Only `path:` is a URL scheme.
    for name in [".shell:dir", "path:."] {
        let dir = s.dir().join(name);
        fs::create_dir(&dir).unwrap();
        symlink(&drv, dir.join("shell.drv")).unwrap();
    }
    let args = |sub, what| {
        [
            "--option",
            "experimental-features",
            "nix-command flakes",
            sub,
            what,
        ]
    };
    for sub in ["print-dev-env", "develop", "eval", "build"] {
        let why = f.reason("nix", &args(sub, "nixpkgs"));
        assert!(
            why.contains("flake registry references (nixpkgs#…)"),
            "{sub}: {why}"
        );
        for (what, reason) in [
            (drv.as_str(), "is a store path"),
            ("./nixpkgs", "is a store path"),
            ("./shell.drv", "is a store path"),
            ("./shell:link", "is a store path"),
            (".shell:dir/shell.drv", "is a store path"),
            (".#shell^out", "selects outputs"),
        ] {
            let why = f.reason("nix", &args(sub, what));
            assert!(
                why.contains(&format!("the installable '{what}' {reason}")),
                "{sub}: {why}"
            );
        }
    }
    for link in ["./nixpkgs", "./shell.drv", ".shell:dir/shell.drv"] {
        let b = f.both("nix", &args("print-dev-env", link));
        assert!(b.real.status.success(), "{link}: {}", stderr(&b.real));
        Checks::default().same(link, &b);
    }
    for link in ["shell.drv", "path:./shell.drv"] {
        let why = f.reason("nix", &args("print-dev-env", link));
        assert!(
            why.contains("not a flake") && !why.contains("falling back"),
            "{link}: {why}"
        );
    }
}

#[test]
fn dev_shells_use_the_overridden_features_and_fall_back_on_demand() {
    let s = store!();
    let f = Farm::new(&s);
    s.write(
        "shell/flake.nix",
        r#"{ outputs = { self }: {
          devShells.@SYSTEM@.default = derivation {
            name = "impure"; system = "@SYSTEM@"; builder = "@SHELL@"; __impure = true;
          };
          devShells.@SYSTEM@.broken = throw "broken shell";
        }; }"#,
    );
    let shell = format!("path:{}/shell", s.dir().display());
    let xp = "nix-command flakes ca-derivations impure-derivations";
    let conf = "experimental-features = git-hashing";
    let mut c = Checks::default();
    for sub in ["develop", "print-dev-env"] {
        let run = |input: &str| {
            f.ours("nix")
                .env("NIX_CONFIG", conf)
                .env("IETS_NIX_FALLBACK", "never")
                .args(["--experimental-features", xp, sub, input])
                .output()
                .unwrap()
        };
        let err = stderr(&run(&shell));
        c.check(
            &format!("{sub} falls back on __impure"),
            err.contains("falling back to nix: impure derivations"),
            &err,
        );
        c.check(
            &format!("{sub} respects the replacement feature list"),
            !err.contains("git-hashing"),
            &err,
        );
        let err = stderr(&run(&format!("{shell}#broken")));
        c.check(
            &format!("{sub} reports ordinary failures directly"),
            err.contains("broken shell") && !err.contains("falling back"),
            &err,
        );
    }
    let native = s
        .iets()
        .env("NIX_CONFIG", conf)
        .args([
            "print-dev-env",
            "--option",
            "experimental-features",
            xp,
            &shell,
        ])
        .output()
        .unwrap();
    let err = stderr(&native);
    c.check(
        "native print-dev-env keeps the evaluation trace and feature override",
        !native.status.success()
            && err.contains("impure derivations")
            && err.contains("flake.nix")
            && !err.contains("git-hashing")
            && !err.contains("falling back"),
        &err,
    );
}

#[test]
fn fallbacks() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let parse = ["--parse", "-E", "1"];
    c.same(
        "--parse execs the real nix-instantiate",
        &f.both("nix-instantiate", &parse),
    );
    // --iets-option is ours: the fallback execs nix without it
    let ours = f
        .ours("nix-instantiate")
        .args(["--iets-option", "workers", "2"])
        .args(parse)
        .output()
        .unwrap();
    let real = f.real("nix-instantiate").args(parse).output().unwrap();
    c.same(
        "--iets-option never reaches the fallback nix",
        &Both {
            ours: ours.clone(),
            real,
        },
    );
    c.check(
        "the fallback prints one line on stderr",
        stderr(&ours).contains("iets: falling back to nix-instantiate:"),
        stderr(&ours),
    );
    let o = f
        .ours("nix-instantiate")
        .env("IETS_NIX_FALLBACK", "never")
        .args(parse)
        .output()
        .unwrap();
    c.check(
        "IETS_NIX_FALLBACK=never exits 1",
        o.status.code() == Some(1),
        stderr(&o),
    );
    // IETS_NIX_FALLBACK=always execs the real binary even for what iets handles
    let native = ["--eval", "-E", "1 + 1"];
    let forced = f
        .ours("nix-instantiate")
        .env("IETS_NIX_FALLBACK", "always")
        .args(native)
        .output()
        .unwrap();
    let real = f.real("nix-instantiate").args(native).output().unwrap();
    c.check(
        "IETS_NIX_FALLBACK=always runs the real nix-instantiate",
        forced.stdout == real.stdout
            && forced.status.code() == real.status.code()
            && stderr(&forced)
                .contains("iets: falling back to nix-instantiate: IETS_NIX_FALLBACK is always"),
        stderr(&forced),
    );
    // a broken setting is one reason to want the real nix: the switch is
    // read before the settings are
    let broken = f
        .ours("nix-instantiate")
        .env("IETS_NIX_FALLBACK", "always")
        .env("IETS_WORKERS", "many")
        .args(native)
        .output()
        .unwrap();
    c.check(
        "IETS_NIX_FALLBACK=always runs the real nix-instantiate with a broken setting",
        broken.stdout == real.stdout && broken.status.code() == real.status.code(),
        stderr(&broken),
    );
    // `iets nix-instantiate …` is the same command
    let sub = s
        .iets()
        .env("IETS_NIX_BIN_DIR", &f.real)
        .env("NIX_REMOTE", "daemon")
        .env("IETS_NIX_FALLBACK", "always")
        .env("IETS_WORKERS", "many")
        .arg("nix-instantiate")
        .args(native)
        .output()
        .unwrap();
    c.check(
        "IETS_NIX_FALLBACK=always runs the real nix-instantiate as an iets subcommand",
        sub.stdout == real.stdout && sub.status.code() == real.status.code(),
        stderr(&sub),
    );
    // with a broken setting the real nix still comes from IETS_NIX_BIN_DIR
    let fake = s.dir().join("fakebin");
    fs::create_dir(&fake).unwrap();
    fs::write(fake.join("nix-instantiate"), "#!/bin/sh\necho FAKE\n").unwrap();
    fs::set_permissions(
        fake.join("nix-instantiate"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let faked = f
        .ours("nix-instantiate")
        .env("IETS_NIX_BIN_DIR", &fake)
        .env("IETS_NIX_FALLBACK", "always")
        .env("IETS_WORKERS", "many")
        .args(native)
        .output()
        .unwrap();
    c.check(
        "a broken setting keeps IETS_NIX_BIN_DIR for the forced fallback",
        stdout(&faked).trim() == "FAKE",
        format!("{}{}", stdout(&faked), stderr(&faked)),
    );
    // the file sets it too, for an admin who turned the real nix off
    let toml = s.dir().join("xdg/iets/iets.toml");
    fs::create_dir_all(toml.parent().unwrap()).unwrap();
    fs::write(&toml, "nix-fallback = \"never\"\n").unwrap();
    let o = f
        .ours("nix-instantiate")
        .args(["--parse", "-E", "1"])
        .output()
        .unwrap();
    fs::remove_file(&toml).unwrap();
    c.check(
        "nix-fallback = never in iets.toml exits 1",
        o.status.code() == Some(1) && stderr(&o).contains("nix-fallback is never"),
        stderr(&o),
    );

    // a nix-bin-dir of iets's own names: the fallback stops instead of looping
    let lp = s.dir().join("loop");
    fs::create_dir(&lp).unwrap();
    for n in NAMES {
        symlink(iets_e2e::iets_bin(), lp.join(n)).unwrap();
    }
    let looped = timeout(
        f.ours("nix-instantiate")
            .env("IETS_NIX_BIN_DIR", &lp)
            .env("PATH", &lp)
            .args(parse),
    );
    c.check(
        "nix-bin-dir full of iets: the fallback stops",
        looped.as_ref().is_some_and(|o| {
            o.status.code() == Some(1)
                && stderr(o).contains("cannot fall back to nix-instantiate: not found on PATH")
        }),
        looped.as_ref().map(stderr).unwrap_or("timed out".into()),
    );

    // the farm shadows the real nix out of PATH and no IETS_NIX_BIN_DIR is
    // set: the fallback finds nix through the farm's marker
    let shadow = s.dir().join("shadow");
    fs::create_dir(&shadow).unwrap();
    symlink(resolved("bash"), shadow.join("bash")).unwrap();
    let ours = f
        .ours("nix-instantiate")
        .env("PATH", format!("{}:{}", f.bin.display(), shadow.display()))
        .env_remove("IETS_NIX_BIN_DIR")
        .args(["--parse", "-E", "1 + 1"])
        .output()
        .unwrap();
    let real = f
        .real("nix-instantiate")
        .args(["--parse", "-E", "1 + 1"])
        .output()
        .unwrap();
    c.same("the fallback through the farm marker", &Both { ours, real });

    let repl = f.ours("nix").args(["repl", "--version"]).output().unwrap();
    c.check(
        "the 'nix' name falls back",
        stderr(&repl).contains("iets: falling back to nix:"),
        stderr(&repl),
    );

    let why = f.reason(
        "nix-instantiate",
        &["--eval", "-E", "builtins.fetchMercurial ./."],
    );
    c.check(
        "fetchMercurial falls back with one 'iets:' prefix",
        why.contains(
            "iets: falling back to nix-instantiate: builtins.fetchMercurial is not supported\n",
        ),
        &why,
    );

    let ifd = r#"import (derivation { name = "x"; system = builtins.currentSystem; builder = "@SHELL@"; args = ["-c" "echo 42 > $out"]; })"#;
    let ifd = fs::read_to_string(s.write("ifd.nix", ifd)).unwrap();
    c.same(
        "import from derivation falls back",
        &f.both("nix-instantiate", &["--eval", "-E", &ifd]),
    );
    let o = s
        .iets()
        .args(["eval", "--impure", "-E", &ifd])
        .output()
        .unwrap();
    c.check(
        "iets eval builds an import from derivation",
        o.status.success() && stdout(&o) == "42",
        stderr(&o),
    );

    // `impure-derivations` is accepted because iets falls back where it
    // meets `__impure`, so the real nix answers with or without the feature
    let impure =
        r#"(derivation { name = "x"; system = "x"; builder = "x"; __impure = true; }).drvPath"#;
    for xp in ["nix-command", "ca-derivations impure-derivations"] {
        let line = [
            "--option",
            "experimental-features",
            xp,
            "--eval",
            "-E",
            impure,
        ];
        let b = f.both("nix-instantiate", &line);
        c.check(
            &format!("__impure with '{xp}' is left to the real nix"),
            b.ours.stdout == b.real.stdout
                && b.ours.status.code() == b.real.status.code()
                && stderr(&b.ours).contains("impure derivations are not supported"),
            show(&b),
        );
    }

    // priced with IETS_NIX_FALLBACK=never, so the real run never happens
    let script = s.write(
        "script.sh",
        "#! /usr/bin/env nix-shell\n#! nix-shell -p hello -i bash\necho hi\n",
    );
    for (name, args, want) in [
        ("nix", &["fmt", "--json"][..], "'--json' is not implemented"),
        (
            "nix",
            &["run", "--debugger", ".#a"],
            "'--debugger' is not implemented",
        ),
        (
            "nix",
            &["run", ".#a", "--version"],
            "'--version' is not implemented",
        ),
        (
            "nix",
            &["run", "-k", "HOME", ".#a"],
            "--keep-env-var does not make sense without --ignore-env",
        ),
        (
            "nix",
            &["run", "--store", "unix:///elsewhere", ".#a"],
            "'--store' names a store that is not the local one",
        ),
        (
            "nix-shell",
            &["-p", "hello", "--run", "true"],
            "'-p' is not implemented",
        ),
        (
            "nix",
            &["develop", "--phase", "build"],
            "'--phase' is not implemented",
        ),
        (
            "nix",
            &["develop", "--profile", "p"],
            "'--profile' is not implemented",
        ),
        (
            "nix",
            &["develop", "--redirect", "a", "b"],
            "'--redirect' is not implemented",
        ),
        ("nix-shell", &[script.to_str().unwrap()], "a '#!' script"),
        (
            "nix",
            &["eval", "--write-to", "out", "--expr", "1"],
            "'--write-to' is not implemented",
        ),
        (
            "nix",
            &["flake", "metadata", "."],
            "falling back to nix: subcommand 'flake'",
        ),
        (
            "nix",
            &[
                "--extra-experimental-features",
                "git-hashing",
                "print-dev-env",
            ],
            "the experimental feature 'git-hashing' is not implemented",
        ),
        (
            "nix",
            &["eval", "--expr", "1", "--experimental-features", "no-such"],
            "the experimental feature 'no-such' is not implemented",
        ),
        (
            "nix-instantiate",
            &[
                "--option",
                "extra-experimental-features",
                "parse-toml-timestamps",
                "--eval",
                "-E",
                "1",
            ],
            "the experimental feature 'parse-toml-timestamps' is not implemented",
        ),
    ] {
        let why = f.reason(name, args);
        c.check(
            &format!("{name} {} falls back", args.join(" ")),
            why.contains(want),
            &why,
        );
    }
    for (r, want) in [
        (
            "nixpkgs#lib.version",
            "flake registry references (nixpkgs#…) are not supported",
        ),
        (
            "github:NixOS/nixpkgs#lib.version",
            "only local paths are supported",
        ),
    ] {
        let why = f.reason("nix", &["eval", r]);
        c.check(
            &format!("nix eval {r} falls back"),
            why.contains("iets: falling back to nix: ")
                && why.contains(want)
                && !why.contains("nix: iets: "),
            &why,
        );
    }
}

/// `c`'s output, or `None` and a kill after 20 seconds.
fn timeout(c: &mut Command) -> Option<Output> {
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
    Some(child.wait_with_output().unwrap())
}

/// The exit code of `c` with stdout on /dev/full.
#[cfg(target_os = "linux")]
fn to_full(c: &mut Command) -> Option<i32> {
    let full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    c.stdout(full)
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .code()
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_stdout() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    // `nix eval` reports a failed write and exits 1, the legacy names exit 0
    // as `std::cout` lets them, and nothing aborts
    for (name, args, want) in [
        ("nix", &["eval", "--expr", "1"][..], 1),
        ("nix-instantiate", &["--eval", "-E", "1"], 0),
    ] {
        let (o, r) = (
            to_full(f.ours(name).args(args)),
            to_full(f.real(name).args(args)),
        );
        c.check(
            &format!("{name} > /dev/full"),
            o == Some(want) && r == Some(want),
            format!("ours {o:?}, real {r:?}"),
        );
    }
}

/// Files where a store path would be, which the store never registered:
/// what an interrupted copy leaves.
fn leftover(s: &Store, args: &[&str]) -> String {
    stdout(&ok(s.nix("nix-store").arg("--print-fixed-path").args(args)))
}

#[test]
fn fetchers() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    s.write("tb/f", "hi\n");
    ok(Command::new("tar")
        .current_dir(s.dir())
        .args(["-czf", "x.tar.gz", "tb"]));
    let tgz = format!("file://{}/x.tar.gz", s.dir().display());
    let sha = "113a52l57f2jv9fh9igj2xh2mi0is40flxbkqi69wbh7nlybkcbm";
    let tb_hash = stdout(&ok(s
        .nix("nix-hash")
        .args(["--type", "sha256", "--base32"])
        .arg(s.dir().join("tb"))));
    for p in [
        leftover(&s, &["sha256", sha, "leftover"]),
        leftover(&s, &["sha256", &"0".repeat(52), "leftover"]),
    ] {
        fs::write(p, "stale\n").unwrap();
    }
    let t = leftover(&s, &["--recursive", "sha256", &tb_hash, "leftover-tree"]);
    fs::create_dir(&t).unwrap();
    fs::write(Path::new(&t).join("f"), "stale\n").unwrap();

    c.same(
        "fetchTarball without a hash prints the real result",
        &f.both(
            "nix-instantiate",
            &["--eval", "-E", &format!("builtins.fetchTarball \"{tgz}\"")],
        ),
    );
    // ours runs first, so the file is not in the store yet
    s.write("hello.txt", "hello fetchurl\n");
    let fu = format!("file://{}/hello.txt", s.dir().display());
    let cases = [
        (
            "fetchurl with a sha256 has nix's store path",
            "nix-instantiate",
            vec!["--eval", "-E"],
            format!(r#"builtins.fetchurl {{ url = "{fu}"; sha256 = "{sha}"; name = "fu"; }}"#),
        ),
        (
            "nix eval reads what fetchurl got",
            "nix",
            vec!["eval", "--impure", "--raw", "--expr"],
            format!(
                r#"builtins.readFile (builtins.fetchurl {{ url = "{fu}"; sha256 = "{sha}"; }})"#
            ),
        ),
        (
            "fetchurl without a hash in an impure evaluation",
            "nix-instantiate",
            vec!["--eval", "-E"],
            format!(r#"builtins.fetchurl "{fu}""#),
        ),
        (
            "fetchurl without a hash in a pure evaluation",
            "nix",
            vec!["eval", "--raw", "--expr"],
            format!(r#"builtins.fetchurl "{fu}""#),
        ),
        (
            "fetchurl does not take an invalid path",
            "nix",
            vec!["eval", "--impure", "--raw", "--expr"],
            format!(
                r#"builtins.readFile (builtins.fetchurl {{ url = "{fu}"; sha256 = "{sha}"; name = "leftover"; }})"#
            ),
        ),
        (
            "fetchTarball does not take an invalid path",
            "nix",
            vec!["eval", "--impure", "--raw", "--expr"],
            format!(
                r#"builtins.readFile (builtins.fetchTarball {{ url = "{tgz}"; sha256 = "{tb_hash}"; name = "leftover-tree"; }} + "/f")"#
            ),
        ),
    ];
    for (label, name, mut a, e) in cases {
        a.push(&e);
        let b = f.both(name, &a);
        // Nix 2.36 reads the tree at the path of a `fetchTarball` with a
        // hash when the store did not register it (docs/reference/divergences.md)
        if label == "fetchTarball does not take an invalid path" {
            let ran = b.ours.status.success() && b.real.status.success();
            let ok = ran && stdout(&b.ours) == "hi" && stdout(&b.real) == "stale";
            c.check(label, ok, show(&b));
            continue;
        }
        c.same(label, &b);
    }
    // a mismatch exits 1, where nix exits 102 (docs/reference/builtins.md)
    let e = format!(
        r#"builtins.fetchurl {{ url = "{fu}"; sha256 = "{}"; name = "leftover"; }}"#,
        "0".repeat(52)
    );
    let b = f.both("nix", &["eval", "--impure", "--raw", "--expr", &e]);
    c.check(
        "fetchurl with a wrong hash does not take an invalid path",
        b.ours.status.code() == Some(1)
            && b.real.status.code() == Some(102)
            && b.ours.stdout.is_empty()
            && stderr(&b.ours).contains("hash mismatch"),
        show(&b),
    );
}

fn git(repo: &Path, args: &[&str]) -> String {
    stdout(&e2e::git(repo, args))
}

/// builtins.fetchGit of a working tree, clean and dirty, with
/// `export-ignore`, and of a commit by `rev` and by `ref`, which iets reads
/// itself. Then `lib.fileset.gitTracked`, which calls it.
#[test]
fn fetch_git() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let repo = s.dir().join("fetchgit repo");
    fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("a"), "a\n").unwrap();
    fs::write(repo.join("sub/b"), "b\n").unwrap();
    fs::write(repo.join("sub/ign"), "i\n").unwrap();
    fs::write(repo.join(".gitattributes"), "sub/ign export-ignore\n").unwrap();
    git(&repo, &["add", "-A"]);
    let commit = |m: &str, date: &str| e2e::git_commit(&repo, m, date);
    commit("one", "1700000000 +0000");
    let rev = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["tag", "light"]);
    git(&repo, &["tag", "-a", "-m", "ann", "ann"]);
    // a branch the working tree is not on
    git(&repo, &["checkout", "-q", "-b", "more"]);
    fs::write(repo.join("a"), "a2\n").unwrap();
    fs::write(repo.join("x"), "x\n").unwrap();
    fs::set_permissions(repo.join("x"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a", repo.join("l")).unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{rev},m"),
        ],
    );
    commit("two", "1700000100 +0000");
    git(&repo, &["checkout", "-q", "main"]);

    let show_expr = |arg: &str| {
        format!(
            r#"let r = builtins.fetchGit ({arg}); in builtins.removeAttrs r [ "outPath" ] // {{ out = r.outPath; ls = builtins.attrNames (builtins.readDir r); a = builtins.readFile (r + "/a"); }}"#
        )
    };
    let path = format!("\"{}\"", repo.display());
    let url = format!(
        "\"file://{}\"",
        repo.display().to_string().replace(' ', "%20")
    );
    let one = |c: &mut Checks, label: &str, arg: &str, mode: &str| {
        let args = ["eval", mode, "--json", "--expr", &show_expr(arg)];
        c.same(&format!("fetchGit {label}"), &native(&f, &s, &args));
    };
    for (label, arg, mode) in [
        ("of a clean working tree", path.clone(), "--impure"),
        ("of a file URL", url.clone(), "--impure"),
        (
            "with name, shallow and exportIgnore = false",
            format!(r#"{{ url = {path}; name = "x"; shallow = true; exportIgnore = false; }}"#),
            "--impure",
        ),
        (
            "of a rev",
            format!(r#"{{ url = {path}; rev = "{rev}"; }}"#),
            "--impure",
        ),
        (
            "of a ref",
            format!(r#"{{ url = {path}; ref = "main"; }}"#),
            "--impure",
        ),
        (
            "of an unlocked tree in pure mode",
            path.clone(),
            "--pure-eval",
        ),
        (
            "of a ref that is a tag",
            format!(r#"{{ url = {path}; ref = "light"; }}"#),
            "--impure",
        ),
        (
            "of an annotated tag",
            format!(r#"{{ url = {path}; ref = "refs/tags/ann"; }}"#),
            "--impure",
        ),
        (
            "of a branch with an executable, a symlink and a submodule",
            format!(r#"{{ url = {path}; ref = "more"; }}"#),
            "--impure",
        ),
        (
            "of a rev and a ref",
            format!(r#"{{ url = {path}; rev = "{rev}"; ref = "more"; }}"#),
            "--impure",
        ),
        (
            "of a rev with exportIgnore = false",
            format!(r#"{{ url = {path}; rev = "{rev}"; exportIgnore = false; }}"#),
            "--impure",
        ),
        (
            "of a ref that names nothing",
            format!(r#"{{ url = {path}; ref = "nope"; }}"#),
            "--impure",
        ),
    ] {
        one(&mut c, label, &arg, mode);
    }
    let tree_cases = [
        ("of a set", format!(r#"{{ type = "git"; url = {url}; }}"#)),
        (
            "of a rev",
            format!(r#"{{ type = "git"; url = {url}; rev = "{rev}"; }}"#),
        ),
        (
            "that is not shallow",
            format!(r#"{{ type = "git"; url = {url}; shallow = false; }}"#),
        ),
        ("of a URL", format!("\"git+{}", &url[1..])),
    ];
    let tree = |c: &mut Checks, state: &str| {
        for (label, arg) in &tree_cases {
            let expr = format!(
                r#"let r = builtins.fetchTree ({arg}); in builtins.removeAttrs r [ "outPath" ] // {{ out = r.outPath; }}"#
            );
            let args = ["eval", "--impure", "--json", "--expr", &expr];
            c.same(
                &format!("fetchTree {label}, {state}"),
                &native(&f, &s, &args),
            );
        }
    };
    tree(&mut c, "clean");
    let empty = s.dir().join("empty");
    fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "-q"]);
    let no_commit = |c: &mut Checks, state: &str| {
        let expr = format!(
            r#"builtins.removeAttrs (builtins.fetchTree {{ type = "git"; url = "file://{}"; }}) [ "outPath" ]"#,
            empty.display()
        );
        let args = ["eval", "--impure", "--json", "--expr", &expr];
        c.same(
            &format!("fetchTree without a commit, {state}"),
            &native(&f, &s, &args),
        );
    };
    no_commit(&mut c, "clean");
    fs::write(empty.join("staged"), "s\n").unwrap();
    git(&empty, &["add", "staged"]);
    no_commit(&mut c, "dirty");
    // a rev locks the result, not where a pure evaluation reads it from: the
    // repository is no part of the run, so iets refuses where nix reads it
    // (docs/reference/divergences.md)
    let pinned = show_expr(&format!(r#"{{ url = {path}; rev = "{rev}"; }}"#));
    let b = native(
        &f,
        &s,
        &["eval", "--pure-eval", "--json", "--expr", &pinned],
    );
    c.check(
        "fetchGit of a rev in pure mode is a read outside the run",
        b.ours.status.code() == Some(1)
            && b.real.status.code() == Some(0)
            && b.ours.stdout.is_empty()
            && stderr(&b.ours).contains("is forbidden in pure evaluation mode"),
        show(&b),
    );
    fs::write(repo.join("a"), "changed\n").unwrap();
    fs::write(repo.join("untracked"), "new\n").unwrap();
    fs::write(repo.join(".gitattributes"), "sub/b export-ignore\n").unwrap();
    git(&repo, &["add", ".gitattributes"]);
    one(&mut c, "of a dirty working tree", &path, "--impure");
    tree(&mut c, "dirty");
    let o = f
        .ours("nix")
        .args([
            "eval",
            "--impure",
            "--raw",
            "--expr",
            &format!("(builtins.fetchGit {path}).outPath"),
        ])
        .output()
        .unwrap();
    let want = format!("warning: Git tree '{}' is dirty", repo.display());
    c.check(
        "fetchGit of a dirty tree warns as Nix does",
        stderr(&o).contains(&want),
        stderr(&o),
    );
    let Ok(np) = env::var("IETS_TEST_NIXPKGS") else {
        eprintln!("skipped gitTracked: IETS_TEST_NIXPKGS unset");
        return;
    };
    let root = format!("(/. + {path})");
    let tracked = format!(
        "let lib = import {np}/lib; fs = lib.fileset; s = fs.toSource {{ root = {root}; fileset = fs.gitTracked {root}; }}; in [ s.outPath (builtins.attrNames (builtins.readDir s)) ]"
    );
    let e = ["eval", "--impure", "--json", "--expr", &tracked];
    c.same(
        "lib.fileset.gitTracked of a dirty working tree",
        &f.both("nix", &e),
    );
    git(
        &repo,
        &["checkout", "-q", "HEAD", "--", "a", ".gitattributes"],
    );
    fs::remove_file(repo.join("untracked")).unwrap();
    c.same(
        "lib.fileset.gitTracked of a clean working tree",
        &f.both("nix", &e),
    );
}

/// fetchGit with `submodules = true` on a working tree, compared with Nix:
/// nested submodules, a gitlink missing from `.gitmodules`, and an edit
/// inside a nested submodule.
#[test]
fn fetch_git_submodules() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let init = |dir: &Path, file: &str| {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        fs::write(dir.join(file), format!("{file}\n")).unwrap();
        git(dir, &["add", "-A"]);
        e2e::git_commit(dir, "init", "1700000000 +0000");
    };
    let add = |repo: &Path, url: &Path, at: &str| {
        let url = url.to_str().unwrap();
        let args = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            url,
            at,
        ];
        git(repo, &args);
        git(repo, &["add", "-A"]);
        e2e::git_commit(repo, "sub", "1700000100 +0000");
    };
    let leaf = s.dir().join("leaf");
    let mid = s.dir().join("mid");
    let repo = s.dir().join("super repo");
    init(&leaf, "c");
    init(&mid, "b");
    add(&mid, &leaf, "leaf");
    init(&repo, "a");
    add(&repo, &mid, "mid");
    let update = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "update",
        "--init",
        "--recursive",
    ];
    git(&repo, &update);
    let rev = git(&repo, &["rev-parse", "HEAD"]);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{rev},unnamed"),
        ],
    );
    e2e::git_commit(&repo, "gitlink", "1700000200 +0000");

    let arg = format!(r#"{{ url = "{}"; submodules = true; }}"#, repo.display());
    let expr = format!(
        r#"let r = builtins.fetchGit {arg}; in builtins.removeAttrs r [ "outPath" ] // {{ out = r.outPath; c = builtins.readFile (r + "/mid/leaf/c"); }}"#
    );
    let args = ["eval", "--impure", "--json", "--expr", &expr];
    c.same("fetchGit with submodules", &native(&f, &s, &args));
    // the driver of a submodule is in the config of the submodule
    let marker = s.dir().join("ran");
    let clean = format!("touch '{}'; cat", marker.display());
    git(
        &repo.join("mid/leaf"),
        &["config", "filter.x.clean", &clean],
    );
    fs::write(repo.join("mid/leaf/.gitattributes"), "* filter=x\n").unwrap();
    // the same size, or git does not read the file
    fs::write(repo.join("mid/leaf/c"), "d\n").unwrap();
    c.same(
        "fetchGit with a dirty nested submodule",
        &native(&f, &s, &args),
    );
    c.check("no driver ran", !marker.exists(), String::new());
}

/// fetchGit of a working tree with a filter driver, as Git LFS installs one.
#[test]
fn fetch_git_filter_driver() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let repo = s.dir().join("filtered");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    let attributes = "*.bin filter=up\nz filter=slow\n";
    fs::write(repo.join(".gitattributes"), attributes).unwrap();
    fs::write(repo.join("a.bin"), "LOWER\n").unwrap();
    fs::write(repo.join("plain"), "p\n").unwrap();
    fs::write(repo.join("z"), "z\n").unwrap();
    git(&repo, &["add", "-A"]);
    e2e::git_commit(&repo, "one", "1700000000 +0000");
    for (key, value) in [
        ("filter.up.clean", "tr a-z A-Z"),
        ("filter.up.smudge", "tr A-Z a-z"),
        ("filter.up.required", "true"),
        // the index is then younger than the other files
        ("filter.slow.smudge", "sleep 0.1; cat"),
    ] {
        git(&repo, &["config", key, value]);
    }
    let expr = format!(
        r#"let r = builtins.fetchGit "{}"; in builtins.removeAttrs r [ "outPath" ] // {{ out = r.outPath; a = builtins.readFile (r + "/a.bin"); }}"#,
        repo.display()
    );
    let args = ["eval", "--impure", "--json", "--expr", &expr];
    let checkout = || {
        for name in ["a.bin", "z"] {
            fs::remove_file(repo.join(name)).unwrap();
        }
        git(&repo, &["checkout", "-q", "--", "a.bin", "z"]);
    };
    checkout();
    let content = fs::read_to_string(repo.join("a.bin")).unwrap();
    assert_eq!(content, "lower\n", "the driver of the checkout");
    c.same("a new checkout", &native(&f, &s, &args));
    fs::write(repo.join("a.bin"), "lower\n").unwrap();
    c.same("a file written again", &native(&f, &s, &args));
    checkout();
    c.same("a second checkout", &native(&f, &s, &args));
    fs::write(repo.join("plain"), "q\n").unwrap();
    c.same("another file changed", &native(&f, &s, &args));
}

/// fetchGit of a repository that is not a working tree, which iets clones
/// itself as Nix does: by `rev`, by `ref`, the default branch, `allRefs`,
/// `shallow`, submodules, and a `narHash` that is wrong.
#[test]
fn fetch_git_remote() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let leaf = s.dir().join("leaf");
    fs::create_dir_all(&leaf).unwrap();
    git(&leaf, &["init", "-q", "-b", "trunk"]);
    fs::write(leaf.join("c"), "c\n").unwrap();
    git(&leaf, &["add", "-A"]);
    e2e::git_commit(&leaf, "leaf", "1700000000 +0000");
    let work = s.dir().join("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "trunk"]);
    fs::write(work.join("a"), "a\n").unwrap();
    git(&work, &["add", "-A"]);
    e2e::git_commit(&work, "one", "1700000100 +0000");
    let leaf_url = leaf.to_str().unwrap();
    git(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            leaf_url,
            "leaf",
        ],
    );
    // Nix resolves a relative URL against `file:///tmp/…` to `file://tmp/…`,
    // which it then refuses
    let leaf_bare = format!("file://{}", s.dir().join("leaf.git").display());
    let set_url = [
        "config",
        "-f",
        ".gitmodules",
        "submodule.leaf.url",
        &leaf_bare,
    ];
    git(&work, &set_url);
    git(&work, &["add", "-A"]);
    e2e::git_commit(&work, "two", "1700000200 +0000");
    let main = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["checkout", "-q", "-b", "feature"]);
    fs::write(work.join("b"), "b\n").unwrap();
    git(&work, &["add", "-A"]);
    e2e::git_commit(&work, "three", "1700000300 +0000");
    let feature = git(&work, &["rev-parse", "HEAD"]);
    for (from, to) in [(&leaf, "leaf.git"), (&work, "super.git")] {
        let to = s.dir().join(to);
        git(
            s.dir(),
            &[
                "clone",
                "-q",
                "--bare",
                from.to_str().unwrap(),
                to.to_str().unwrap(),
            ],
        );
    }
    let url = format!("file://{}", s.dir().join("super.git").display());
    let show = r#"r: builtins.removeAttrs r [ "outPath" ] // { out = r.outPath; n = r.revCount or null; }"#;
    for (label, arg) in [
        ("rev", format!(r#"{{ url = "{url}"; rev = "{main}"; }}"#)),
        ("default branch", format!(r#"{{ url = "{url}"; }}"#)),
        ("ref", format!(r#"{{ url = "{url}"; ref = "feature"; }}"#)),
        (
            "allRefs",
            format!(r#"{{ url = "{url}"; rev = "{feature}"; allRefs = true; }}"#),
        ),
        (
            "shallow",
            format!(r#"{{ url = "{url}"; rev = "{main}"; shallow = true; }}"#),
        ),
        (
            "submodules",
            format!(r#"{{ url = "{url}"; rev = "{main}"; submodules = true; }}"#),
        ),
    ] {
        let expr = format!("({show}) (builtins.fetchGit {arg})");
        let args = ["eval", "--impure", "--json", "--expr", &expr];
        c.same(&format!("fetchGit {label}"), &native(&f, &s, &args));
    }
    // a cached `allRefs` rev is read without asking the remote
    let leaf_git = s.dir().join("leaf.git");
    let gone = s.dir().join("leaf.git.gone");
    fs::rename(&leaf_git, &gone).unwrap();
    let leaf_rev = git(&leaf, &["rev-parse", "HEAD"]);
    let at = format!(
        r#"(builtins.fetchGit {{ url = "{leaf_bare}"; rev = "{leaf_rev}"; allRefs = true; }}).rev"#
    );
    let o = f
        .ours("nix")
        .env("IETS_CACHE", "0")
        .args(["eval", "--impure", "--raw", "--expr", &at])
        .output()
        .unwrap();
    c.check(
        "a cached allRefs rev does not ask the remote for its HEAD",
        o.status.success() && !stderr(&o).contains("HEAD ref"),
        stderr(&o),
    );
    fs::rename(&gone, &leaf_git).unwrap();
    // offline, a cached clone still answers, and a new download is an error
    let offline = |expr: &str| {
        let mut o = f.ours("nix");
        o.env("IETS_OFFLINE", "1").env("IETS_CACHE", "0");
        o.args(["eval", "--impure", "--raw", "--expr", expr])
            .output()
            .unwrap()
    };
    let at = format!(r#"builtins.fetchGit {{ url = "{url}"; rev = "{main}"; }}"#);
    let o = offline(&format!("({at}).narHash"));
    c.check(
        "offline, a cached rev is read",
        o.status.success(),
        stderr(&o),
    );
    fs::write(work.join("c"), "c\n").unwrap();
    git(&work, &["add", "-A"]);
    e2e::git_commit(&work, "four", "1700000500 +0000");
    let new = git(&work, &["rev-parse", "HEAD"]);
    let bare = s.dir().join("super.git");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "feature"]);
    let at = format!(r#"builtins.fetchGit {{ url = "{url}"; rev = "{new}"; allRefs = true; }}"#);
    let o = offline(&format!("({at}).narHash"));
    let refused = stderr(&o).contains("IETS_OFFLINE is set");
    c.check("offline, an uncached rev is refused", refused, stderr(&o));
    // `ext::` runs a command, and a submodule's URL skips fetchGit's URL
    // checks. iets refuses it even when the user's git config allows it.
    let marker = s.dir().join("pwned");
    let evil = s.dir().join("evil");
    fs::create_dir_all(&evil).unwrap();
    git(&evil, &["init", "-q", "-b", "trunk"]);
    let ext = format!("ext::sh -c touch% {}", marker.display());
    let modules = format!("[submodule \"x\"]\n\tpath = x\n\turl = {ext}\n");
    fs::write(evil.join(".gitmodules"), modules).unwrap();
    git(&evil, &["add", "-A"]);
    let gitlink = format!("160000,{main},x");
    git(&evil, &["update-index", "--add", "--cacheinfo", &gitlink]);
    e2e::git_commit(&evil, "evil", "1700000400 +0000");
    let evil_rev = git(&evil, &["rev-parse", "HEAD"]);
    let config = s.dir().join("gitconfig");
    fs::write(&config, "[protocol \"ext\"]\n\tallow = always\n").unwrap();
    let expr = format!(
        r#"(builtins.fetchGit {{ url = "file://{}"; rev = "{evil_rev}"; submodules = true; }}).narHash"#,
        evil.display()
    );
    let o = f
        .ours("nix")
        .env("IETS_NIX_BIN_DIR", s.failing_nix())
        .env("GIT_CONFIG_GLOBAL", &config)
        .args(["eval", "--impure", "--raw", "--expr", &expr])
        .output()
        .unwrap();
    c.check(
        "a submodule with an ext:: URL runs no command",
        !o.status.success() && !marker.exists(),
        stderr(&o),
    );
    let wrong = "sha256-aWV0cy1naXQtbWlzbWF0Y2gtbmV2ZXItc3RvcmVkISE=";
    let expr = format!(
        r#"(builtins.fetchGit {{ url = "{url}"; rev = "{main}"; narHash = "{wrong}"; }}).rev"#
    );
    let ours = f
        .ours("nix")
        .env("IETS_NIX_BIN_DIR", s.failing_nix())
        .args(["eval", "--impure", "--raw", "--expr", &expr])
        .output()
        .unwrap();
    c.check(
        "fetchGit with a wrong narHash",
        !ours.status.success() && stderr(&ours).contains("NAR hash mismatch in input"),
        stderr(&ours),
    );
}

/// fetchGit with `verifyCommit`, against a commit signed with an SSH key,
/// fetched from a remote repository and read from a working tree.
#[test]
fn fetch_git_verify_commit() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let keygen = |name: &str, kind: &str| {
        let key = s.dir().join(name);
        let out = Command::new("ssh-keygen")
            .args(["-q", "-t", kind, "-N", "", "-f"])
            .arg(&key)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        let public = fs::read_to_string(key.with_extension("pub")).unwrap();
        (key, public.split(' ').nth(1).unwrap().to_string())
    };
    let (signer, good) = keygen("good", "ed25519");
    let (_, bad) = keygen("bad", "ed25519");
    let work = s.dir().join("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "trunk"]);
    fs::write(work.join("a"), "a\n").unwrap();
    git(&work, &["add", "-A"]);
    e2e::git_commit(&work, "unsigned", "1700000000 +0000");
    let unsigned = git(&work, &["rev-parse", "HEAD"]);
    fs::write(work.join("b"), "b\n").unwrap();
    git(&work, &["add", "-A"]);
    let key = format!("user.signingkey={}", signer.display());
    let sign = ["-c", "gpg.format=ssh", "-c", &key, "-c", "user.name=iets"];
    let sign = [&sign[..], &["-c", "user.email=iets@example.com"]].concat();
    git(
        &work,
        &[&sign[..], &["commit", "-q", "-S", "-m", "signed"]].concat(),
    );
    let signed = git(&work, &["rev-parse", "HEAD"]);
    let bare = s.dir().join("work.git");
    git(
        s.dir(),
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let url = format!("file://{}", bare.display());
    let list = format!(
        r#"[ {{ type = "ssh-ed25519"; key = "{bad}"; }} {{ type = "ssh-ed25519"; key = "{good}"; }} ]"#
    );
    for (label, arg) in [
        (
            "good key",
            format!(r#"url = "{url}"; rev = "{signed}"; publicKey = "{good}";"#),
        ),
        (
            "wrong key",
            format!(r#"url = "{url}"; rev = "{signed}"; publicKey = "{bad}";"#),
        ),
        (
            "key list",
            format!(r#"url = "{url}"; rev = "{signed}"; publicKeys = {list};"#),
        ),
        (
            "unsigned",
            format!(r#"url = "{url}"; rev = "{unsigned}"; publicKey = "{good}";"#),
        ),
        (
            "verifyCommit off",
            format!(
                r#"url = "{url}"; rev = "{unsigned}"; verifyCommit = false; publicKey = "{good}";"#
            ),
        ),
        (
            "working tree",
            format!(
                r#"url = "file://{}"; publicKey = "{good}";"#,
                work.display()
            ),
        ),
    ] {
        let expr = format!("(builtins.fetchGit {{ {arg} }}).narHash");
        let args = [
            "eval",
            "--impure",
            "--raw",
            "--extra-experimental-features",
            "verified-fetches",
            "--expr",
            &expr,
        ];
        c.same(&format!("fetchGit {label}"), &native(&f, &s, &args));
    }
    // Nix writes `ssh-ecdsa` into the allowed signers, which OpenSSH rejects
    let (ecdsa, public) = keygen("ecdsa", "ecdsa");
    let key = format!("user.signingkey={}", ecdsa.display());
    let sign = [&["-c", "gpg.format=ssh", "-c", &key][..], &sign[4..]].concat();
    git(
        &work,
        &[
            &sign[..],
            &["commit", "-q", "-S", "--allow-empty", "-m", "ecdsa"],
        ]
        .concat(),
    );
    let rev = git(&work, &["rev-parse", "HEAD"]);
    let expr = format!(
        r#"(builtins.fetchGit {{ url = "file://{}"; rev = "{rev}"; keytype = "ssh-ecdsa"; publicKey = "{public}"; }}).narHash"#,
        work.display()
    );
    let mut o = f.ours("nix");
    o.env("IETS_NIX_BIN_DIR", s.failing_nix());
    let o = o
        .args(["eval", "--impure", "--raw", "--expr", &expr])
        .output()
        .unwrap();
    c.check(
        "an ECDSA signature verifies",
        o.status.success(),
        stderr(&o),
    );
}

/// fetchGit with `lfs`: a pointer file holds its object, which a small
/// batch API server hands out.
#[test]
fn fetch_git_lfs() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let object = b"the large file\n".repeat(100);
    let hex = |b: &[u8]| -> String {
        Sha256::digest(b)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let oid = hex(&object);
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    // the second object only the `.lfsconfig` endpoint hands out
    let other = b"the other file\n".repeat(100);
    let other_oid = hex(&other);
    let batch = |oid: &str, size: usize, path: &str| {
        format!(
            r#"{{"objects":[{{"oid":"{oid}","size":{size},"actions":{{"download":{{"href":"{base}/{path}"}}}}}}]}}"#
        )
    };
    let size = object.len();
    let (first, second) = (batch(&oid, size, "a"), batch(&other_oid, other.len(), "b"));
    let (served, other_served) = (object.clone(), other.clone());
    thread::spawn(move || {
        for conn in server.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut b).unwrap_or(0) == 1 {
                head.push(b[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .and_then(|n| n.trim().parse().ok())
                .unwrap_or(0);
            let _ = conn.read_exact(&mut vec![0; len]);
            let (status, body) = match head.split(' ').take(2).collect::<Vec<_>>()[..] {
                ["post", "/custom/objects/batch"] => ("200 OK", second.as_bytes()),
                ["post", p] if !p.starts_with("/custom") => ("200 OK", first.as_bytes()),
                ["get", "/a"] => ("200 OK", &served[..]),
                ["get", "/b"] => ("200 OK", &other_served[..]),
                _ => ("404 Not Found", &b""[..]),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = conn.write_all(&[reply.as_bytes(), body].concat());
        }
    });
    let work = s.dir().join("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "trunk"]);
    // the batch API is at `<origin>.git/info/lfs`
    git(&work, &["remote", "add", "origin", &format!("{base}/repo")]);
    fs::write(work.join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
    let pointer =
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n");
    fs::write(work.join("big.bin"), pointer).unwrap();
    fs::write(work.join("small"), "small\n").unwrap();
    fs::write(
        work.join("flake.nix"),
        r#"{
          inputs.self.lfs = true;
          outputs = { self }: { result = [ self.outPath (builtins.readFile (self + "/big.bin")) ]; };
        }"#,
    ).unwrap();
    git(&work, &["add", "-A"]);
    e2e::git_commit(&work, "lfs", "1700000000 +0000");
    let rev_was = git(&work, &["rev-parse", "HEAD"]);
    let rev = rev_was.clone();
    let expr = format!(
        r#"builtins.readFile ((builtins.fetchGit {{ url = "file://{}"; rev = "{rev}"; lfs = true; }}) + "/big.bin")"#,
        work.display()
    );
    let args = ["eval", "--impure", "--raw", "--expr", &expr];
    c.same("fetchGit lfs", &native(&f, &s, &args));
    let flake = format!("git+file://{}?rev={rev}#result", work.display());
    let result = native(&f, &s, &["eval", "--json", &flake]);
    c.check(
        "pinned root flake LFS tree and contents",
        result.real.status.success()
            && result.ours.status.success()
            && result.ours.stdout == result.real.stdout,
        show(&result),
    );
    // git-lfs takes an `lfs.url` as it is, also from a committed `.lfsconfig`
    git(&work, &["remote", "remove", "origin"]);
    let lfsconfig = format!("[lfs]\n\turl = {base}/custom\n");
    fs::write(work.join(".lfsconfig"), lfsconfig).unwrap();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{other_oid}\nsize {}\n",
        other.len()
    );
    fs::write(work.join("big.bin"), pointer).unwrap();
    git(&work, &["add", "-A"]);
    e2e::git_commit(&work, "lfsconfig", "1700000001 +0000");
    let rev = git(&work, &["rev-parse", "HEAD"]);
    let expr = expr.replace(&rev_was, &rev);
    let mut o = f.ours("nix");
    o.env("IETS_NIX_BIN_DIR", s.failing_nix());
    let o = o
        .args(["eval", "--impure", "--raw", "--expr", &expr])
        .output()
        .unwrap();
    c.check(
        "a committed .lfsconfig names the endpoint",
        o.status.success() && o.stdout == other,
        stderr(&o),
    );
}

/// Both runs, with a failing `nix` for iets, so a match shows iets fetched
/// on its own.
fn native(f: &Farm, s: &Store, args: &[&str]) -> Both {
    let nonix = s.failing_nix();
    f.both_with("nix", args, |c| {
        c.env("IETS_NIX_BIN_DIR", &nonix);
    })
}
