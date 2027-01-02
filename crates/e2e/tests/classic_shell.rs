//! nix-shell, nix develop, nix fmt and nix run in classic mode, against
//! the real Nix, on the fake stdenv of `tests/e2e/pkgs/shell.nix`.
#![cfg(unix)]

use iets_e2e::{e2e, store};

#[cfg(target_os = "linux")]
use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use e2e::classic::{Both, Checks, Farm, env_lines, first_error, link, show};
use e2e::{Store, ok, resolved, stderr, stdout};

/// Both sides start this bash: nix-shell would evaluate `<nixpkgs>` for one.
fn bash() -> PathBuf {
    resolved("bash")
}

fn same_env(c: &mut Checks, label: &str, b: &Both) {
    let (a, o) = (env_lines(&b.real.stdout), env_lines(&b.ours.stdout));
    let only = |x: &[String], y: &[String]| {
        x.iter()
            .filter(|l| !y.contains(l))
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
    };
    c.check(
        &format!("{label} ({} variables)", a.len()),
        a == o && !a.is_empty() && b.ours.status.code() == b.real.status.code(),
        format!(
            "only real {:?}\n  only ours {:?}\n  ours stderr {}\n  real stderr {}",
            only(&a, &o),
            only(&o, &a),
            stderr(&b.ours),
            stderr(&b.real)
        ),
    );
}

/// The links in `cache`'s roots store, the target of the first, and whether
/// `store` names that link a root of it.
fn rooted(s: &Store, cache: &Path, store: &[&str]) -> (Vec<String>, String, bool) {
    let ls = e2e::ls(&cache.join("roots"));
    let first = ls.first().map(|l| cache.join("roots").join(l));
    let target = first.as_deref().map(link).unwrap_or_default();
    let held = first.is_some_and(|l| {
        stdout(&ok(s
            .nix("nix-store")
            .args(store)
            .args(["--query", "--roots", &target])))
        .contains(l.to_str().unwrap())
    });
    (ls, target, held)
}

#[test]
fn nix_shell() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let shell = s.pkgs().join("shell.nix");
    let shell = shell.to_str().unwrap();
    let both = |a: &[&str], g: &dyn Fn(&mut Command)| {
        f.both_with("nix-shell", a, |c| {
            c.env("NIX_BUILD_SHELL", bash());
            g(c);
        })
    };
    c.same(
        "nix-shell --run 'echo $name'",
        &both(&[shell, "--run", "echo $name"], &|_| {}),
    );
    same_env(
        &mut c,
        "nix-shell --run env",
        &both(&[shell, "--run", "env"], &|_| {}),
    );
    same_env(
        &mut c,
        "nix-shell --pure --run env",
        &both(&[shell, "--pure", "--run", "env"], &|_| {}),
    );
    #[cfg(target_os = "linux")]
    {
        let allowed = sched_getaffinity(None).unwrap();
        let core = (0..CpuSet::MAX_CPU)
            .find(|&cpu| allowed.is_set(cpu))
            .unwrap();
        let mut one = CpuSet::new();
        one.set(core);
        let limited = |cmd: &mut Command| {
            // SAFETY: the child only makes the sched_setaffinity syscall before exec.
            unsafe { cmd.pre_exec(move || sched_setaffinity(None, &one).map_err(Into::into)) };
        };
        let b = both(
            &[shell, "--cores", "0", "--run", "echo $NIX_BUILD_CORES"],
            &limited,
        );
        assert!(b.real.status.success(), "{}", stderr(&b.real));
        c.same("default shell build cores under restricted affinity", &b);
    }
    c.same(
        "nix-shell --pure --keep FOO",
        &both(
            &[
                shell,
                "--pure",
                "--keep",
                "FOO",
                "--run",
                r#"echo "[$FOO]""#,
            ],
            &|c| {
                c.env("FOO", "bar");
            },
        ),
    );
    // --command is interactive unless stdin is not a tty
    c.same(
        "nix-shell --command, stdin not a tty",
        &both(&[shell, "--command", "echo $name"], &|c| {
            c.stdin(Stdio::null());
        }),
    );

    // shell.nix wins over default.nix, and passAsFile
    let t = r#"derivation {
  name = "classic-e2e-shell";
  system = "@SYSTEM@";
  builder = "@SHELL@";
  args = [ "-c" "echo hi > $out" ];
  MARK = "from-@WHICH@";
  passAsFile = "BIG";
  BIG = "big-value";
}
"#;
    s.write("shellnix/shell.nix", &t.replace("@WHICH@", "shell-nix"));
    s.write("shellnix/default.nix", &t.replace("@WHICH@", "default-nix"));
    let sh = s.dir().join("shellnix");
    let here = |c: &mut Command| {
        c.current_dir(&sh);
    };
    c.same(
        "nix-shell with no argument prefers shell.nix",
        &both(&["--run", "echo $MARK; cat $BIGPath"], &here),
    );
    c.same(
        "nix-shell --run 'exit 3' keeps the exit code",
        &both(&["--run", "exit 3"], &here),
    );
    s.write("shellnix/twice.nix", "{ x = import ./shell.nix; }\n");
    c.same(
        "nix-shell -A x -A x needs a single derivation",
        &both(
            &["twice.nix", "-A", "x", "-A", "x", "--run", "echo $MARK"],
            &here,
        ),
    );
    let empty = s.dir().join("empty");
    fs::create_dir(&empty).unwrap();
    c.same(
        "nix-shell with no shell.nix or default.nix",
        &both(&["--run", "true"], &|c| {
            c.current_dir(&empty);
        }),
    );
}

/// nix-shell keeps what it realised under GC roots of its own. The
/// collection runs on a builder store.
#[cfg(target_os = "linux")]
#[test]
fn nix_shell_roots() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    s.write(
        "shellroot/shell.nix",
        r#"let
  dep = derivation {
    name = "shellroot-dep";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    args = [ "-c" "echo building the dep >&2; echo @NONCE@ > $out" ];
  };
in derivation {
  name = "shellroot-shell";
  system = "@SYSTEM@";
  builder = "@SHELL@";
  args = [ "-c" "echo hi > $out" ];
  DEP = dep;
}
"#,
    );
    let b = s.builder("sr", &[("substituters", ""), ("builders", "")]);
    let wd = s.dir().join("shellroot");
    let enter = |cache: &Path, extra: &[&str]| {
        f.ours("nix-shell")
            .env("IETS_CACHE_DIR", cache)
            .env("NIX_BUILD_SHELL", bash())
            .current_dir(&wd)
            .args(extra)
            .args(["--option", "store", &b.url(), "--run", "true"])
            .output()
            .unwrap()
    };
    let gc = || ok_status(s.nix("nix-store").args(["--store", &b.store(), "--gc"]));
    let cache = s.dir().join("shellroots");
    let s1 = enter(&cache, &[]);
    let (ls, target, held) = rooted(&s, &cache, &["--store", &b.store()]);
    c.check(
        "nix-shell roots the input it realised",
        s1.status.success()
            && stderr(&s1).contains("building the dep")
            && ls.len() == 1
            && target.ends_with("-shellroot-dep")
            && held,
        format!("{ls:?} -> {target}: {}", stderr(&s1)),
    );
    // the collection keeps the rooted output, so the next entry builds nothing
    let collected = gc();
    let kept = b.real(&target).exists();
    let stale = e2e::stale_root(&cache);
    let s2 = enter(&cache, &[]);
    c.check(
        "nix-shell sweeps a root unused for the TTL",
        !stale.is_symlink(),
        "",
    );
    c.check(
        "a collection leaves nix-shell's root, and the next entry builds nothing",
        collected && kept && s2.status.success() && !stderr(&s2).contains("building the dep"),
        stderr(&s2),
    );
    let cg = s
        .iets()
        .args(["cache", "gc", "--ttl", "0", "--cache-dir"])
        .arg(&cache)
        .output()
        .unwrap();
    c.check(
        "iets cache gc sweeps nix-shell's roots",
        cg.status.success()
            && stdout(&cg).contains(&format!("{}/roots: 1 of 1 entries", cache.display()))
            && !cache.join("roots").join(&ls[0]).exists(),
        stdout(&cg),
    );
    // with shell-gc-root off, the same collection takes the output
    let off = s.dir().join("shellroots-off");
    let flag = ["--iets-option", "shell-gc-root", "false"];
    let s3 = enter(&off, &flag);
    let no_roots = !off.join("roots").exists();
    let collected = gc();
    let s4 = enter(&off, &flag);
    c.check(
        "shell-gc-root = false keeps no root, and the collection takes the output",
        s3.status.success() && no_roots && collected && stderr(&s4).contains("building the dep"),
        stderr(&s4),
    );
}

fn ok_status(c: &mut Command) -> bool {
    c.output().map(|o| o.status.success()).unwrap_or(false)
}

#[test]
fn nix_develop() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let r = format!("path:{}", s.pkgs().display());
    let bash = bash();
    let bash = bash.to_str().unwrap();
    same_env(
        &mut c,
        "nix develop -c env",
        &f.both("nix", &["develop", &r, "-c", "env"]),
    );
    c.same(
        "nix develop -c bash -c 'echo $name'",
        &f.both("nix", &["develop", &r, "-c", bash, "-c", "echo $name"]),
    );
    c.same(
        "nix develop preserves a literal --iets-option in the environment and command",
        &f.both(
            "nix",
            &[
                "develop",
                &r,
                "-s",
                "MODE",
                "--iets-option",
                "-c",
                bash,
                "-c",
                r#"echo "$MODE $1""#,
                "bash",
                "--iets-option",
            ],
        ),
    );
    same_env(
        &mut c,
        "nix develop --ignore-environment --keep HOME --keep PATH",
        // without PATH the real nix finds no bash in the sandbox
        &f.both(
            "nix",
            &["develop", &r, "-i", "-k", "HOME", "-k", "PATH", "-c", "env"],
        ),
    );
    c.same(
        "nix develop -u HOME",
        &f.both(
            "nix",
            &[
                "develop",
                &r,
                "-u",
                "HOME",
                "-c",
                bash,
                "-c",
                r#"echo "[$HOME]""#,
            ],
        ),
    );
    // one link in the roots store, which a second entry replaces in place
    let cache = s.dir().join("devcache");
    let run = |cache: &Path, extra: &[&str]| -> Output {
        f.ours("nix")
            .env("IETS_CACHE_DIR", cache)
            .arg("develop")
            .args(extra)
            .args([&r, "-c", "true"])
            .output()
            .unwrap()
    };
    let stale = e2e::stale_root(&cache);
    let (a, b) = (run(&cache, &[]), run(&cache, &[]));
    c.check(
        "nix develop sweeps a root unused for the TTL",
        !stale.is_symlink(),
        "",
    );
    let (ls, target, held) = rooted(&s, &cache, &[]);
    c.check(
        "nix develop keeps the shell's environment under a GC root",
        a.status.success()
            && b.status.success()
            && ls.len() == 1
            && target.ends_with("-env")
            && held,
        format!("{ls:?} -> {target}: {}", stderr(&a)),
    );
    let off = s.dir().join("devcache-off");
    let o = run(&off, &["--iets-option", "shell-gc-root", "false"]);
    c.check(
        "shell-gc-root = false keeps no root for nix develop",
        o.status.success() && !off.join("roots").exists(),
        stderr(&o),
    );
}

/// The flake's formatter.<system>, built once and kept alive by an out-link
/// that is also a GC root.
#[test]
fn nix_fmt() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let dir = s.dir().join("fmtflake");
    fs::create_dir(&dir).unwrap();
    for n in ["config.nix", "env.nix"] {
        fs::copy(s.pkgs().join(n), dir.join(n)).unwrap();
    }
    // a versioned name and no meta.mainProgram: the program is `fmt-e2e`
    s.write(
        "fmtflake/flake.nix",
        r#"{
  outputs = { self }:
    let inherit (import ./config.nix) mkDerivation system shell; in {
      formatter.${system} = mkDerivation {
        name = "fmt-e2e-1.0";
        buildCommand = ''
          mkdir -p $out/bin
          printf '#!%s\necho "PRJ_ROOT=$PRJ_ROOT"\necho "args:$@"\n' ${shell} > $out/bin/fmt-e2e
          chmod +x $out/bin/fmt-e2e
        '';
      };
    };
}
"#,
    );
    s.write(
        "fmtflake/flake.lock",
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    );
    let cache = s.dir().join("fmtcache");
    let both = |a: &[&str]| {
        f.both_with("nix", a, |c| {
            c.env("IETS_CACHE_DIR", &cache).current_dir(&dir);
        })
    };
    let stale = e2e::stale_root(&cache);
    let first = both(&["fmt"]);
    c.same("nix fmt with no arguments", &first);
    c.check(
        "nix fmt sweeps a root unused for the TTL",
        !stale.is_symlink(),
        "",
    );
    c.check(
        "nix fmt runs the formatter",
        stdout(&first.ours).contains("args:"),
        show(&first),
    );
    c.same("nix fmt with paths", &both(&["fmt", "a.nix", "sub/b.nix"]));
    c.same(
        "nix fmt -- --write x.nix",
        &both(&["fmt", "--", "--write", "x.nix"]),
    );
    // an edit invalidates silently, and json-log-path gets the record
    let text = fs::read_to_string(dir.join("flake.nix")).unwrap();
    fs::write(dir.join("flake.nix"), text + "\n# edited\n").unwrap();
    let jl = s.dir().join("fmt-jlog");
    let inv = f
        .ours("nix")
        .env("IETS_CACHE_DIR", &cache)
        .current_dir(&dir)
        .args(["fmt", "--option", "json-log-path", jl.to_str().unwrap()])
        .output()
        .unwrap();
    let n = fs::read_to_string(&jl)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(r#""code":"cache-invalidated""#))
        .count();
    c.check(
        "nix fmt: an invalidation is silent on stderr and one record",
        inv.status.success() && !stderr(&inv).contains("re-evaluating") && n == 1,
        format!("{n} records: {}", stderr(&inv)),
    );
    let (ls, target, held) = rooted(&s, &cache, &[]);
    c.check(
        "nix fmt keeps the formatter under a GC root",
        ls.len() == 1 && target.starts_with(s.store_dir().to_str().unwrap()) && held,
        format!("{ls:?} -> {target}"),
    );
    let gc = s
        .iets()
        .args(["cache", "gc", "--ttl", "0", "--cache-dir"])
        .arg(&cache)
        .output()
        .unwrap();
    c.check(
        "iets cache gc sweeps the roots store",
        gc.status.success()
            && stdout(&gc).contains(&format!("{}/roots: 1 of 1 entries", cache.display()))
            && ls
                .first()
                .is_some_and(|l| !cache.join("roots").join(l).exists()),
        stdout(&gc),
    );
    // a flake with no formatter: nix's own message, and no fallback
    let nofmt = f.both_with("nix", &["fmt"], |c| {
        c.current_dir(s.pkgs());
    });
    c.same("nix fmt without a formatter output", &nofmt);
    let want = format!("does not provide attribute 'formatter.{}'", e2e::system());
    c.check(
        "nix fmt names the missing attribute itself",
        stderr(&nofmt.ours).contains(&want)
            && stderr(&nofmt.real).contains(&want)
            && !stderr(&nofmt.ours).contains("falling back"),
        show(&nofmt),
    );
}

const RUN_FLAKE: &str = r#"{
  outputs = { self }:
    let
      inherit (import ./config.nix) mkDerivation system shell;
      prog = name: bin: code: mkDerivation {
        inherit name;
        buildCommand = ''
          mkdir -p $out/bin
          printf '#!%s\necho "%s:$0"\nfor a in "$@"; do echo "arg:$a"; done\nexit %s\n' \
            ${shell} ${bin} ${toString code} > $out/bin/${bin}
          chmod +x $out/bin/${bin}
        '';
      };
      p = self.packages.${system};
    in {
      packages.${system} = {
        default = prog "run-default-1.0" "run-default" 0;
        main = prog "run-main-1.0" "other" 0 // { meta.mainProgram = "other"; };
        pn = prog "zzz-1.0" "run-pn" 0 // { pname = "run-pn"; };
        fail = prog "run-fail-2" "run-fail" 7;
        both = prog "run-both" "run-both" 0;
        none = prog "run-none" "elsewhere" 0;
        env = mkDerivation {
          name = "run-env";
          buildCommand = ''
            mkdir -p $out/bin
            printf '#!%s\necho "A=''${A-unset} KEEP=''${KEEP-unset} HOME=''${HOME-unset}"\n' \
              ${shell} > $out/bin/run-env
            chmod +x $out/bin/run-env
          '';
        };
      };
      apps.${system} = {
        hello = { type = "app"; program = "${p.default}/bin/run-default"; };
        both = { type = "app"; program = "${p.main}/bin/other"; };
        script = { type = "app"; program = toString ./script.sh; };
        copied = { type = "app"; program = "${./script.sh}"; };
        outside = { type = "app"; program = "/bin/sh"; };
        drv = p.default;
        untyped = { program = "${p.default}/bin/run-default"; };
        noprogram = { type = "app"; };
      };
    };
}
"#;

fn run_flake(s: &Store) -> PathBuf {
    let dir = s.dir().join("runflake");
    fs::create_dir(&dir).unwrap();
    for n in ["config.nix", "env.nix"] {
        fs::copy(s.pkgs().join(n), dir.join(n)).unwrap();
    }
    s.write("runflake/flake.nix", RUN_FLAKE);
    s.write(
        "runflake/flake.lock",
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    );
    let script = s.write("runflake/script.sh", "#!@SHELL@\necho \"script:$1\"\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    s.write(
        "runflake/tools.nix",
        r#"let inherit (import ./config.nix) mkDerivation shell; in {
  tool = mkDerivation {
    name = "run-file-3";
    buildCommand = ''
      mkdir -p $out/bin
      printf '#!%s\necho "file:$1"\n' ${shell} > $out/bin/run-file
      chmod +x $out/bin/run-file
    '';
  };
}
"#,
    );
    dir
}

/// A separate builder gets the derivation. The program and a script
/// from the Git working tree both run in the local store.
#[cfg(target_os = "linux")]
#[test]
fn nix_run_git_and_builder() {
    let s = store!();
    let b = s.builder("b", &[]);
    let dir = run_flake(&s);
    e2e::git(&dir, &["init", "-q"]);
    e2e::git(&dir, &["add", "."]);
    e2e::git_commit(&dir, "init", "1700000000 +0000");
    let run = |args: &[&str]| {
        stdout(&ok(s
            .iets()
            .env("IETS_CONFIG", format!("builder = \"{}\"", b.url()))
            .current_dir(&dir)
            .arg("run")
            .args(args)))
    };
    let program = run(&[".#hello"]);
    let path = program.strip_prefix("run-default:").unwrap();
    let out = path.strip_suffix("/bin/run-default").unwrap();
    assert!(b.real(out).join("bin/run-default").is_file());
    assert!(Path::new(path).is_file());
    let local = run(&["--store", "daemon", ".#pn"]);
    let path = local.strip_prefix("run-pn:").unwrap();
    let out = path.strip_suffix("/bin/run-pn").unwrap();
    assert!(Path::new(path).is_file());
    assert!(!b.real(out).exists());
    assert_eq!(run(&[".#script"]), "script:");
    s.write("runflake/script.sh", "#!@SHELL@\necho changed\n");
    assert_eq!(run(&[".#script"]), "changed");
}

/// Bash reports its argv[0]. The name must reach both exec and argv[0]
/// unchanged, including when the cache supplies it without a daemon.
#[cfg(target_os = "linux")]
#[test]
fn non_utf8_program_names() {
    let s = store!();
    let f = Farm::new(&s);
    let dir = run_flake(&s);
    fs::write(dir.join("suffix"), b"run-\n\xff").unwrap();
    s.write(
        "runflake/flake.nix",
        r#"{
      outputs = { self }:
        let
          inherit (import ./config.nix) mkDerivation system shell;
          suffix = builtins.readFile ./suffix;
          pkg = mkDerivation {
            name = "raw-name";
            buildCommand = ''
              mkdir -p "$out/bin"
              ln -s ${shell} "$out/bin/$(printf 'run-\n\377')"
            '';
          };
          main = pkg // { meta.mainProgram = suffix; };
        in {
          apps.${system}.app = { type = "app"; program = "${pkg}/bin/${suffix}"; };
          packages.${system} = { inherit main; pn = pkg // { pname = suffix; }; };
          formatter.${system} = main;
        };
    }"#,
    );
    for args in [
        &["run", ".#app"][..],
        &["run", ".#main"],
        &["run", ".#pn"],
        &["fmt"],
    ] {
        for cached in [false, true] {
            let mut cmd = f.ours("nix");
            cmd.env("IETS_CACHE_DIR", s.dir().join("bytecache"))
                .env("IETS_NIX_FALLBACK", "never")
                .current_dir(&dir)
                .args(args)
                .args(["--", "-c", r#"printf '%s' "$0""#]);
            if cached {
                cmd.env("NIX_DAEMON_SOCKET_PATH", s.dir().join("no-socket"));
            }
            let o = cmd.output().unwrap();
            assert!(
                o.status.success() && o.stdout.ends_with(b"/bin/run-\n\xff"),
                "{args:?} cached={cached}: {:?} {}",
                o.stdout,
                stderr(&o)
            );
        }
    }
}

/// An app, a package by `meta.mainProgram`, by `pname` and by its name, the
/// arguments, the exit status and the environment flags, as Nix runs them.
#[test]
fn nix_run() {
    let s = store!();
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let dir = run_flake(&s);
    let cache = s.dir().join("runcache");
    let both = |a: &[&str]| {
        f.both_with("nix", a, |c| {
            c.env("IETS_CACHE_DIR", &cache)
                .env("KEEP", "yes")
                .current_dir(&dir);
        })
    };
    let mut ran = |label: &str, a: &[&str], code: i32, want: &str| {
        let b = both(a);
        c.same(label, &b);
        c.check(
            &format!("{label}: the program ran"),
            b.ours.status.code() == Some(code)
                && stdout(&b.ours).contains(want)
                && !stderr(&b.ours).contains("falling back"),
            show(&b),
        );
    };
    ran("nix run", &["run"], 0, "run-default:");
    ran("nix run .#main", &["run", ".#main"], 0, "other:");
    ran("nix run .#pn", &["run", ".#pn"], 0, "run-pn:");
    ran("nix run: an app", &["run", ".#hello"], 0, "run-default:");
    ran(
        "nix run: apps before packages",
        &["run", ".#both"],
        0,
        "other:",
    );
    ran(
        "nix run: arguments",
        &["run", ".#hello", "a", "--", "b c", "--flag", "--"],
        0,
        "arg:a\narg:b c\narg:--flag\narg:--",
    );
    ran(
        "nix run: the installable after --",
        &["run", "--", ".#hello", "--version"],
        0,
        "arg:--version",
    );
    ran(
        "nix run: the exit status",
        &["run", ".#fail"],
        7,
        "run-fail:",
    );
    ran(
        "nix run: a program in the flake's tree",
        &["run", ".#script", "x"],
        0,
        "script:x",
    );
    ran(
        "nix run: a program that is a copied file",
        &["run", ".#copied", "y"],
        0,
        "script:y",
    );
    ran(
        "nix run --file",
        &["run", "-f", "./tools.nix", "tool", "--", "z"],
        0,
        "file:z",
    );
    let home = format!("HOME={}", s.dir().display());
    ran(
        "nix run --set-env-var --unset-env-var",
        &["run", "-s", "A", "1", "-u", "HOME", ".#env"],
        0,
        "A=1 KEEP=yes HOME=unset",
    );
    ran(
        "nix run --ignore-env --keep-env-var",
        &["run", "-i", "-k", "KEEP", ".#env"],
        0,
        "A=unset KEEP=yes HOME=unset",
    );
    ran("nix run: the environment", &["run", ".#env"], 0, &home);
    ran(
        "nix run with a global flag and a literal option name",
        &[
            "--option",
            "pure-eval",
            "false",
            "run",
            "-s",
            "A",
            "--iets-option",
            ".#env",
        ],
        0,
        "A=--iets-option ",
    );

    // an entry starts the program again without the daemon
    let hit = f
        .ours("nix")
        .env("IETS_CACHE_DIR", &cache)
        .env("NIX_DAEMON_SOCKET_PATH", s.dir().join("no-socket"))
        .current_dir(&dir)
        .args(["run", ".#hello", "again"])
        .output()
        .unwrap();
    c.check(
        "nix run: a cache hit needs no daemon",
        hit.status.success() && stdout(&hit).contains("arg:again"),
        stderr(&hit),
    );

    let system = e2e::system();
    for (what, want) in [
        (
            ".#nope",
            format!(
                "does not provide attribute 'apps.{system}.nope', 'packages.{system}.nope', \
                 'legacyPackages.{system}.nope' or 'nope'"
            ),
        ),
        (
            ".#drv",
            format!("error: attribute 'apps.{system}.drv' should have type 'app'"),
        ),
        (
            ".#untyped",
            format!("error: attribute 'apps.{system}.untyped.type' does not exist"),
        ),
        (
            ".#noprogram",
            format!("error: attribute 'apps.{system}.noprogram.program' does not exist"),
        ),
        (
            ".#outside",
            "error: app program '/bin/sh' is not in the Nix store".to_string(),
        ),
        (
            ".#none",
            "/bin/run-none': No such file or directory".to_string(),
        ),
    ] {
        let b = both(&["run", what]);
        c.same(&format!("nix run {what}"), &b);
        let (ours, real) = (first_error(&stderr(&b.ours)), first_error(&stderr(&b.real)));
        c.check(
            &format!("nix run {what}: the error of Nix"),
            ours.contains(&want)
                && real.contains(&want)
                && b.ours.status.code() == Some(1)
                && !stderr(&b.ours).contains("falling back"),
            show(&b),
        );
    }

    // the native command is the same one
    let native = |a: &[&str]| {
        s.iets()
            .env("IETS_CACHE_DIR", &cache)
            .current_dir(&dir)
            .arg("run")
            .args(a)
            .output()
            .unwrap()
    };
    let o = native(&[".#hello", "--", "--help"]);
    c.check(
        "iets run passes what follows -- to the program",
        o.status.success() && stdout(&o).contains("arg:--help"),
        stderr(&o),
    );
    let o = native(&["-s", "A", "--", "--iets-option", "workers", "1", ".#env"]);
    c.check(
        "iets run still accepts settings after a literal --",
        o.status.success() && stdout(&o).contains("A=-- "),
        stderr(&o),
    );
    for value in ["--help", "-h", "--iets-option", "--log-format", "--"] {
        let o = native(&["-s", "A", value, ".#env"]);
        c.check(
            &format!("iets run treats {value} as the value of -s"),
            o.status.success() && stdout(&o).contains(&format!("A={value} ")),
            format!("{} {}", stdout(&o), stderr(&o)),
        );
    }
    let o = s
        .iets()
        .env("IETS_CACHE_DIR", &cache)
        .current_dir(&dir)
        .args(["run", "-s", "A"])
        .arg(OsStr::from_bytes(b"\xff"))
        .arg(".#env")
        .output()
        .unwrap();
    c.check(
        "iets run preserves non-UTF-8 environment values",
        o.status.success() && o.stdout.starts_with(b"A=\xff "),
        format!("{:?} {}", o.stdout, stderr(&o)),
    );
    let o = native(&[".#fail"]);
    c.check(
        "iets run exits with the status of the program",
        o.status.code() == Some(7),
        stderr(&o),
    );
    let o = native(&[".#nope"]);
    c.check(
        "iets run names the missing attribute",
        o.status.code() == Some(1) && stderr(&o).contains(&format!("'apps.{system}.nope'")),
        stderr(&o),
    );
    let o = native(&[".#hello", "--version"]);
    c.check(
        "iets run refuses a flag it does not have",
        o.status.code() == Some(2) && stderr(&o).contains("'--version' is not implemented"),
        stderr(&o),
    );
}

const RUN_CONTEXT_FLAKE: &str = r#"{
  outputs = { self }:
    let
      inherit (import ./config.nix) mkDerivation system shell;
      prog = name: args: mkDerivation ({
        inherit name;
        buildCommand = ''
          mkdir -p $out/bin
          printf '#!%s\necho "%s:$1"\n' ${shell} ${name} > $out/bin/${name}
          chmod +x $out/bin/${name}
        '';
      } // args);
      ca = prog "run-ca" {
        __contentAddressed = true;
        outputHashMode = "recursive";
        outputHashAlgo = "sha256";
      };
      plain = prog "run-plain" { };
      broken = mkDerivation { name = "run-broken"; buildCommand = "exit 1"; };
      also = s: drv: builtins.appendContext s (builtins.getContext "${drv}");
    in {
      packages.${system}.caPackage = ca;
      apps.${system} = {
        ca = { type = "app"; program = "${ca}/bin/run-ca"; };
        mixed = { type = "app"; program = also (toString ./script.sh) plain; };
        asset = {
          type = "app";
          program = also "${plain}/bin/run-plain" (builtins.toFile "run-asset" "data");
        };
        partial = { type = "app"; program = also "${plain}/bin/run-plain" broken; };
      };
    };
}
"#;

/// What the string context of a program names beside the program's own
/// output: a tree only the evaluator has, a build that fails, and an output
/// that has no path before the build.
#[test]
fn nix_run_context() {
    let s = store!(("extra-experimental-features", "ca-derivations"));
    let f = Farm::new(&s);
    let mut c = Checks::default();
    let dir = s.dir().join("ctxflake");
    fs::create_dir(&dir).unwrap();
    for n in ["config.nix", "env.nix"] {
        fs::copy(s.pkgs().join(n), dir.join(n)).unwrap();
    }
    s.write("ctxflake/flake.nix", RUN_CONTEXT_FLAKE);
    s.write(
        "ctxflake/flake.lock",
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    );
    let script = s.write("ctxflake/script.sh", "#!@SHELL@\necho \"script:$1\"\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let cache = s.dir().join("ctxcache");
    let both = |a: &[&str]| {
        f.both_with("nix", a, |c| {
            c.env("IETS_CACHE_DIR", &cache).current_dir(&dir);
        })
    };

    // Run before Nix copies the flake tree into the store.
    let run = |app: &str| {
        ok(f.ours("nix")
            .env("IETS_CACHE_DIR", &cache)
            .current_dir(&dir)
            .args(["run", app, "m"]))
    };
    let o = run(".#mixed");
    c.check(
        "nix run: a program in the flake's tree with a build in its context",
        o.status.success() && stdout(&o) == "script:m",
        stderr(&o),
    );

    // Collect just the extra output or source, leaving the executable in place.
    run(".#asset");
    for (app, suffix) in [(".#mixed", "-run-plain"), (".#asset", "-run-asset")] {
        let name = e2e::ls(&s.store_dir())
            .into_iter()
            .find(|n| n.ends_with(suffix))
            .expect("registered the extra store path");
        let path = s.store_dir().join(name);
        s.nix_store(&["--delete", path.to_str().unwrap()]);
        assert!(!path.exists());
        run(app);
        assert!(path.exists(), "{app} lost {suffix} on a cache hit");
    }

    for n in 1..=2 {
        let b = both(&["run", ".#partial"]);
        c.same(&format!("nix run: a context that fails, run {n}"), &b);
        c.check(
            &format!("nix run: a context that fails stops run {n}"),
            b.ours.status.code() == Some(1) && stdout(&b.ours).is_empty(),
            show(&b),
        );
    }

    for (what, label) in [(".#caPackage", "package"), (".#ca", "app")] {
        let b = both(&["run", what, "x"]);
        c.same(&format!("nix run: a content-addressed {label}"), &b);
        c.check(
            &format!("nix run: a content-addressed {label} runs"),
            b.ours.status.success()
                && stdout(&b.ours) == "run-ca:x"
                && !stderr(&b.ours).contains("falling back"),
            show(&b),
        );
    }
}
