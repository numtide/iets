//! The `grpc://` transport against a nix-grpc-daemon in plaintext standalone
//! mode: no TLS, no niks3, the node schedules onto itself. The daemon fronts
//! a chroot builder store, so this is Linux only.
//!
//! Needs `IETS_TEST_NIX_GRPC_DAEMON`, the nix-grpc-daemon binary.
#![cfg(target_os = "linux")]

use iets_e2e::e2e;

use std::env;
use std::fs;
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Output};
use std::time::Duration;
use std::{io, thread};

use e2e::{Builder, Store, checks_flake, ok, stderr, stdout};
use serde_json::Value;

/// `b` drops before `s`, whose dir it runs in.
struct Grpc {
    b: Builder,
    s: Store,
    url: String,
    log: PathBuf,
    daemon: Child,
}

impl Drop for Grpc {
    fn drop(&mut self) {
        // SAFETY: kill only sends a signal
        unsafe { libc::kill(-(self.daemon.id() as i32), libc::SIGKILL) };
        let _ = self.daemon.wait();
    }
}

impl Grpc {
    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn build(&self, args: &[&str]) -> Output {
        self.s
            .iets()
            .args(["build", "--builder", &self.url, "--no-tracing-cache"])
            .args(args)
            .output()
            .unwrap()
    }
}

#[derive(Clone, Copy)]
enum Proxy {
    Local,
    Socket,
}

fn start() -> Option<Grpc> {
    start_with(Proxy::Local, None, "")
}

/// What a farm needs to build floating content-addressed and dynamic
/// derivations. `dynamic-derivations` is also what makes a builder offer
/// `builder-rpc-v0`.
const CA: &str = "ca-derivations dynamic-derivations";

/// `features` are experimental features of the farm: of the builder's
/// nix-daemon, which builds, and of nix-grpc-daemon, which offers the
/// scheduler the system features they bring.
fn start_with(proxy: Proxy, cache: Option<&str>, features: &str) -> Option<Grpc> {
    start_farm(proxy, cache, features, &[])
}

/// `builder`: more options of the builder's nix-daemon, which nix-grpc-daemon
/// does not read.
fn start_farm(
    proxy: Proxy,
    cache: Option<&str>,
    features: &str,
    builder: &[(&str, &str)],
) -> Option<Grpc> {
    let Ok(bin) = env::var("IETS_TEST_NIX_GRPC_DAEMON") else {
        eprintln!("skipped: IETS_TEST_NIX_GRPC_DAEMON unset");
        return None;
    };
    let s = Store::start_with(&[])?;
    let mut opts = vec![("max-jobs", "4")];
    let mut config = String::new();
    if let Some(url) = cache {
        opts.push(("substituters", url));
        config.push_str(&format!("substituters = {url}\n"));
    }
    if !features.is_empty() {
        opts.push(("extra-experimental-features", features));
        config.push_str(&format!("extra-experimental-features = {features}\n"));
    }
    opts.extend_from_slice(builder);
    let b = s.builder("b", &opts);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let ready_path = s.dir().join("ready");
    let ready = UnixDatagram::bind(&ready_path).unwrap();
    ready.set_nonblocking(true).unwrap();
    let log = s.dir().join("grpc.log");
    let f = fs::File::create(&log).unwrap();
    // The daemon accepts a bound listener on fd 3 using systemd socket activation.
    let activate = r#"LISTEN_FDS=1 LISTEN_PID=$$ exec "$@" 3<&0 </dev/null"#;
    let mut c = s.nix("sh");
    c.args(["-c", activate, "sh", &bin]);
    if !config.is_empty() {
        c.env("NIX_CONFIG", config);
    }
    // Native RPCs normally open the chroot directly to resolve real paths.
    // Only the socket goes through nix-daemon's substitution handler.
    if matches!(proxy, Proxy::Local) {
        c.args(["--proxy-store", &b.store()]);
    }
    c.args(["--listen", &addr.to_string()])
        .arg("--proxy-socket")
        .arg(b.socket())
        .env("NOTIFY_SOCKET", ready_path)
        .stdin(OwnedFd::from(listener))
        .stdout(f.try_clone().unwrap())
        .stderr(f)
        .process_group(0);
    let daemon = c.spawn().unwrap();
    let mut g = Grpc {
        url: format!("grpc://{addr}?insecure=1"),
        s,
        b,
        log,
        daemon,
    };
    // no deadline: the daemon either reports ready or exits
    let mut message = [0; 32];
    let n = loop {
        // before recv, so a daemon that reports ready and then exits is ready
        let exited = g.daemon.try_wait().unwrap();
        match ready.recv(&mut message) {
            Ok(n) => break n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("{e}: {}", g.log()),
        }
        if let Some(status) = exited {
            panic!(
                "nix-grpc-daemon exited ({status}) before it was ready: {}",
                g.log()
            );
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(&message[..n], b"READY=1");
    Some(g)
}

#[test]
fn a_source_tree_and_a_closure() {
    let Some(g) = start() else { return };
    let s = &g.s;

    // built on the daemon, drv and source deleted here first
    let case = e2e::make_case(s, "c1", "iets-grpc-e2e");
    let drv = stdout(&ok(s.nix("nix-instantiate").arg(&case)));
    let src = s.nix_store(&["-q", "--references", &drv]);
    let expected = s.nix_store(&["-q", "--outputs", &drv]);
    let drv_bytes = fs::read(&drv).unwrap();
    ok(s.nix("nix-store").args(["--delete", &drv, &src]));
    let fetch = format!("{}/c1/fetch", s.dir().display());
    let o = g.build(&["--timings", "--fetch-to", &fetch, &case]);
    assert!(o.status.success(), "{}\n{}", stderr(&o), g.log());
    assert_eq!(stdout(&o), expected);
    let store = g.b.store();
    ok(s.nix("nix-store")
        .args(["--store", &store, "--check-validity", &drv, &src]));
    assert_eq!(fs::read(g.b.real(&drv)).unwrap(), drv_bytes);
    let mut want = fs::read(s.dir().join("c1/src/a")).unwrap();
    want.extend(fs::read(s.dir().join("c1/src/sub/b")).unwrap());
    let base = expected.rsplit('/').next().unwrap();
    assert_eq!(fs::read(format!("{fetch}/{base}")).unwrap(), want);

    // the chain cold, --no-build, then warm
    let chain = s.pkgs().join("chain.nix");
    let chain = chain.to_str().unwrap();
    let cdrv = stdout(&ok(s.nix("nix-instantiate").arg(chain)));
    let o = g.build(&["--timings", "--no-build", chain]);
    let err = stderr(&o);
    assert!(o.status.success(), "{err}");
    let closure = s.nix_store(&["-qR", &cdrv]).lines().count();
    assert!(
        err.contains(&format!("query: {closure} paths, {closure} missing")),
        "{err}"
    );
    assert_eq!(
        stdout(&ok(s
            .nix("nix-store")
            .args(["--store", &store, "-q", "--hash", &cdrv]))),
        s.nix_store(&["-q", "--hash", &cdrv])
    );
    assert_eq!(fs::read(g.b.real(&cdrv)).unwrap(), fs::read(&cdrv).unwrap());
    let o = g.build(&["--timings", "--no-build", chain]);
    assert!(stderr(&o).contains(", 0 missing"), "{}", stderr(&o));
}

/// iets under the name `nix`, as the classic package installs it.
fn farm(s: &Store) -> PathBuf {
    let bin = s.dir().join("farm");
    fs::create_dir(&bin).unwrap();
    symlink(iets_e2e::iets_bin(), bin.join("nix")).unwrap();
    bin.join("nix")
}

/// Classic `nix build --store grpc://…` prints what Nix prints for the same
/// store over the worker protocol, and an out-link fetches the output back.
#[test]
fn classic_nix_build() {
    let Some(g) = start() else { return };
    let s = &g.s;
    let nix = farm(s);
    let case = e2e::make_case(s, "c4", "iets-grpc-e2e-classic");
    let tail = [
        "--eval-store",
        "auto",
        "--no-link",
        "--print-out-paths",
        "-f",
        &case,
    ];
    let ours = s
        .iets_as(&nix)
        .env("IETS_NIX_FALLBACK", "never")
        .args(["build", "--store", &g.url])
        .args(tail)
        .output()
        .unwrap();
    assert!(ours.status.success(), "{}\n{}", stderr(&ours), g.log());
    let reference = ok(s
        .nix("nix")
        .args(["build", "--store", &g.b.url()])
        .args(tail));
    assert_eq!(ours.stdout, reference.stdout);

    // A scratch daemon builds unsigned, and registration checks signatures
    // as `nix copy --from` does: a refusal after the fetch is the answer here
    let case = e2e::make_case(s, "c5", "iets-grpc-e2e-link");
    let link = s.dir().join("c5/result");
    let r = s
        .iets_as(&nix)
        .env("IETS_NIX_FALLBACK", "never")
        .args(["build", "--store", &g.url, "--eval-store", "auto", "-o"])
        .arg(&link)
        .args(["--print-out-paths", "-f", &case])
        .output()
        .unwrap();
    let err = stderr(&r);
    if r.status.success() {
        let out = stdout(&r);
        assert_eq!(fs::read_link(&link).unwrap().to_str().unwrap(), out);
        ok(s.nix("nix-store").args(["--check-validity", &out]));
    } else {
        assert!(
            err.contains("lacks a signature by a trusted key"),
            "{err}\n{}",
            g.log()
        );
        assert!(g.log().contains("method=FetchNars"), "never fetched back");
        assert!(err.contains("trusted-public-keys"), "no hint: {err}");
    }
}

/// Each build request carries `max-silent-time` (4a194545), and the daemon
/// enforces it: a build silent for 20 s, with a limit of 2 s, gets the
/// farm's own `TimedOut` verdict, and no warning that the setting is ignored.
#[test]
fn the_farm_enforces_the_build_limits() {
    let Some(g) = start() else { return };
    let s = &g.s;
    let nix = farm(s);
    let mut classic = s.iets_as(&nix);
    classic.env("IETS_NIX_FALLBACK", "never").args([
        "build",
        "--store",
        &g.url,
        "--eval-store",
        "auto",
        "--no-link",
    ]);
    let mut native = s.iets();
    native.args(["build", "--builder", &g.url, "--no-tracing-cache"]);
    for (mode, mut cmd) in [("classic", classic), ("native", native)] {
        let quiet = s.write(
            &format!("c8/{mode}.nix"),
            &format!("derivation {{ name = \"iets-grpc-e2e-quiet-{mode}-@NONCE@\"; system = \"@SYSTEM@\"; builder = \"@SHELL@\"; args = [ \"-c\" \"end=$((SECONDS + 20)); while [ $SECONDS -lt $end ]; do :; done; echo > $out\" ]; }}\n"),
        );
        let o = cmd
            .args(["--option", "max-silent-time", "2", "-f"])
            .arg(&quiet)
            .output()
            .unwrap();
        let err = stderr(&o);
        assert!(!o.status.success(), "{err}\n{}", g.log());
        assert!(
            err.contains("timed out after 2 seconds"),
            "{err}\n{}",
            g.log()
        );
        assert!(
            !err.contains("setting 'max-silent-time' is ignored"),
            "{err}"
        );
    }
}

/// A set of checks gets the same verdicts over grpc as over the worker
/// protocol on the same store.
#[test]
fn the_same_verdicts_as_the_worker_protocol() {
    let Some(g) = start() else { return };
    let s = &g.s;
    // two flakes, so neither run finds the other's outputs built
    let verdicts = |url: &str, dir: &str| -> (Option<i32>, String, Vec<(String, bool)>) {
        let flake = checks_flake(s, dir);
        let o = s
            .iets()
            .args(["build", "--builder", url, "--no-tracing-cache", "--json"])
            .arg(format!("{flake}#checks"))
            .output()
            .unwrap();
        let j: Value =
            serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", stderr(&o)));
        let mut rows: Vec<(String, bool)> = j["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["attr"].as_str().unwrap().into(),
                    r["success"].as_bool().unwrap(),
                )
            })
            .collect();
        rows.sort();
        (o.status.code(), stderr(&o), rows)
    };
    let (gc, gerr, grows) = verdicts(&g.url, "fb-grpc");
    let (wc, _, wrows) = verdicts(&g.b.url(), "fb-worker");
    assert_eq!(gc, wc);
    assert_eq!(grows, wrows);
    assert!(gerr.contains(&format!("{}.bad", e2e::system())), "{gerr}");
    assert!(gerr.contains("about to fail"), "{gerr}");
    assert!(gerr.contains("building fb-chain"), "{gerr}");
}

/// An import builds on the farm and is read from the outputs cache.
#[test]
fn an_import_builds_on_the_farm() {
    let Some(g) = start() else { return };
    let s = &g.s;
    // the scripts end in a builtin (tests/e2e_ifd.rs says why)
    s.write(
        "ifd.nix",
        r#"let
  drv = name: script: derivation {
    inherit name;
    system = "@SYSTEM@";
    builder = "@SHELL@";
    PATH = (import ./pkgs/env.nix).path;
    args = [ "-c" "echo building ${name} @NONCE@; ${script}" ];
  };
  dep = drv "grpc-dep" "echo dep > $out";
  out = drv "grpc-far" "mkdir $out; echo ${dep} > $out/refs; echo '{ a = 6 * 7; }' > $out/default.nix";
in {
  path = out.outPath;
  value = (import out).a;
  refs = builtins.attrNames (builtins.getContext (builtins.readFile "${out}/refs"));
}
"#,
    );
    let o = (s.iets().args(["eval", "--builder", &g.url]))
        .args(["--json", "--strict", "--no-tracing-cache", "ifd.nix"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}\n{}", stderr(&o), g.log());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["value"], 42);
    let refs = v["refs"].as_array().unwrap();
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert!(refs[0].as_str().unwrap().ends_with("-grpc-dep"), "{refs:?}");
    let out = v["path"].as_str().unwrap();
    assert!(!fs::exists(out).unwrap(), "the output stays on the farm");
}

#[test]
fn a_multi_root_build_names_every_attribute() {
    let Some(g) = start() else { return };
    let s = &g.s;
    let a = e2e::make_case(s, "c7a", "iets-grpc-e2e-multi-a");
    let b = e2e::make_case(s, "c7b", "iets-grpc-e2e-multi-b");
    let o = g.build(&["--impure", "-E", &format!("[ (import {a}) (import {b}) ]")]);
    assert!(o.status.success(), "{}\n{}", stderr(&o), g.log());
    for n in ["iets-grpc-e2e-multi-a", "iets-grpc-e2e-multi-b"] {
        assert!(
            stderr(&o).contains(&format!("building {n}")),
            "{}",
            stderr(&o)
        );
    }
    assert_eq!(stdout(&o).lines().count(), 2);
}

#[test]
fn a_substitutable_dep_asks_nothing_below_it() {
    check_substitution(Proxy::Socket, "a", 1);
}

#[test]
fn a_deep_cache_hit_skips_its_cached_input() {
    check_substitution(Proxy::Socket, "top", 3);
}

#[test]
fn a_local_proxy_that_ignores_substitution_falls_back_to_building() {
    check_substitution(Proxy::Local, "a", 3);
}

fn check_substitution(proxy: Proxy, root: &str, assignments: usize) {
    let dir = tempfile::tempdir().unwrap();
    let cache = format!("file://{}?trusted=1", dir.path().display());
    let Some(g) = start_with(proxy, Some(&cache), "") else {
        return;
    };
    let s = &g.s;
    s.write(
        "substitute.nix",
        r#"
let
  drv =
    name: dep: allowSubstitutes:
    derivation {
      inherit name dep allowSubstitutes;
      system = "@SYSTEM@";
      builder = "@SHELL@";
      args = [
        "-c"
        "echo @NONCE@ > $out"
      ];
    };
  top = drv "top" mid true;
  mid = drv "mid" a true;
  a = drv "a" b false;
  b = drv "b" c true;
  c = drv "c" "" true;
in
{
  inherit top a b c;
}
"#,
    );
    let build = |attr: &str| stdout(&ok(s.iets().args(["build", "substitute.nix", "-A", attr])));
    let a = build("a");
    let b = build("b");
    let c = build("c");
    ok(s.nix("nix").args(["copy", "--to", &cache, &a, &b, &c]));

    let o = g.build(&["substitute.nix", "-A", root]);
    assert!(o.status.success(), "{}\n{}", stderr(&o), g.log());
    let log = g.log();
    assert_eq!(log.matches("event=assigned ").count(), assignments, "{log}");
    assert!(g.b.real(&b).exists(), "missing dependency: {b}");
    if matches!(proxy, Proxy::Socket) {
        assert!(!g.b.real(&c).exists(), "unneeded input fetched: {c}");
    }
}

/// `a` and `b` float, and `b` reads `a`. `c` reads `b`, so its
/// input-addressed output has no path until `b` is built. So for `held` and
/// `a`, and only the builder's nix-daemon has the feature `held` requires.
const CA_NIX: &str = r#"
let
  drv = name: script: extra: derivation ({
    inherit name;
    system = "@SYSTEM@";
    builder = "@SHELL@";
    args = [ "-c" script ];
  } // extra);
  ca = { __contentAddressed = true; outputHashMode = "recursive"; outputHashAlgo = "sha256"; };
in rec {
  a = drv "ca-a" "echo a-@NONCE@ > $out" ca;
  b = drv "ca-b" "read -r x < ${a}; echo b-$x > $out" ca;
  c = drv "ca-c" "read -r x < ${b}; echo c-$x > $out" { };
  held = drv "ca-held" "read -r x < ${a}; echo held-$x > $out" { requiredSystemFeatures = [ "only-the-builder" ]; };
}
"#;

/// Builds attribute `attr` of `file` on the farm and fetches it back: the
/// output path and its content.
fn build_and_fetch(g: &Grpc, file: &str, attr: &str) -> (String, String) {
    let fetch = g.s.dir().join(format!("fetch-{attr}"));
    let o = g.build(&["--fetch-to", fetch.to_str().unwrap(), file, "-A", attr]);
    assert!(o.status.success(), "{}\n{}", stderr(&o), g.log());
    let out = stdout(&o);
    let base = out.rsplit('/').next().unwrap();
    let text = fs::read_to_string(fetch.join(base)).unwrap_or_else(|e| panic!("{out}: {e}"));
    (out, text)
}

/// What Nix names the same output, over the worker protocol on the farm's
/// store.
fn nix_out_path(g: &Grpc, file: &str, attr: &str) -> String {
    stdout(&ok(g.s.nix("nix").args([
        "build",
        "--store",
        &g.b.url(),
        // Nix reads a derivation back as a file to take an output of its
        // output, and the farm's store is not at its store directory
        "--eval-store",
        "auto",
        "--extra-experimental-features",
        CA,
        "--no-link",
        "--print-out-paths",
        "-f",
        file,
        attr,
    ])))
}

#[test]
fn a_floating_derivation_builds_on_the_farm() {
    let Some(g) = start_with(Proxy::Local, None, CA) else {
        return;
    };
    g.s.write("ca.nix", CA_NIX);
    let (out, text) = build_and_fetch(&g, "ca.nix", "a");
    assert!(text.starts_with("a-"), "{text}");
    assert_eq!(out, nix_out_path(&g, "ca.nix", "a"));
    let log = g.log();
    assert_eq!(log.matches("event=assigned ").count(), 1, "{log}");
}

/// Each derivation above a floating one goes to the farm resolved: its
/// inputs are the paths the farm built, and its own output path follows
/// from them, as Nix computes it.
#[test]
fn a_chain_above_a_floating_derivation_builds_on_the_farm() {
    let Some(g) = start_with(Proxy::Local, None, CA) else {
        return;
    };
    g.s.write("ca.nix", CA_NIX);
    let (out, text) = build_and_fetch(&g, "ca.nix", "c");
    assert!(text.starts_with("c-b-a-"), "{text}");
    assert_eq!(out, nix_out_path(&g, "ca.nix", "c"));
    let log = g.log();
    assert_eq!(log.matches("event=assigned ").count(), 3, "{log}");

    // No path to ask the farm for `a` and `b`: each goes to a worker again,
    // which answers with the outputs that it holds. `c` then has a path.
    let o = g.build(&["ca.nix", "-A", "c"]);
    assert!(o.status.success(), "{}\n{}", stderr(&o), g.log());
    assert_eq!(stdout(&o), out);
    let log = g.log();
    assert_eq!(log.matches("event=assigned ").count(), 5, "{log}");
}

/// The farm holds the output of `held`, and no worker can build it: the
/// scheduler would wait for one.
#[test]
fn an_output_the_farm_holds_needs_no_worker_once_it_has_a_path() {
    let builder = [("extra-system-features", "only-the-builder")];
    let Some(g) = start_farm(Proxy::Local, None, CA, &builder) else {
        return;
    };
    g.s.write("ca.nix", CA_NIX);
    let out = nix_out_path(&g, "ca.nix", "held");

    let url = format!("{}&restart-grace=5", g.url);
    let o = (g.s.iets())
        .args(["build", "--builder", &url, "--no-tracing-cache"])
        .args(["ca.nix", "-A", "held"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}\n{}", stderr(&o), g.log());
    assert_eq!(stdout(&o), out);
    let log = g.log();
    assert_eq!(log.matches("event=assigned ").count(), 1, "{log}");
}

/// `made` is a dynamic derivation: the builder of `producer` adds `dyn-a`
/// and `dyn-e`, which reads `dyn-a`, to the farm's store, and submits the
/// `.drv` of `dyn-e` as its output (`builder-rpc-v0`). `c` reads what that
/// one builds.
const DYNAMIC_NIX: &str = r#"
let
  env = import ./pkgs/env.nix;
  # In two parts: whole, Nix would take it for the output of `producer`.
  placeholder = builtins.placeholder "out";
  half = builtins.substring 0 20 placeholder;
  rest = builtins.substring 20 40 placeholder;
  producer = derivation {
    # the name of the path that it submits
    name = "dyn-e.drv";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    requiredSystemFeatures = [ "builder-rpc-v0" ];
    __contentAddressed = true;
    outputHashMode = "text";
    outputHashAlgo = "sha256";
    PATH = "@NIX@:${env.path}";
    args = [ "-c" ''
      set -eu
      export NIX_CONFIG='extra-experimental-features = nix-command ca-derivations dynamic-derivations'
      # the client in the sandbox must name paths as the farm's store does
      export NIX_STORE_DIR=$NIX_STORE
      out="${half}""${rest}"
      add() {
        nix derivation add <<EOF
      {
        "name": "$1",
        "version": 4,
        "system": "@SYSTEM@",
        "builder": "@SHELL@",
        "args": ["-c", "$2"],
        "env": {"out": "$out"},
        "inputs": {"drvs": {$3}, "srcs": []},
        "outputs": {"out": {"method": "nar", "hashAlgo": "sha256"}}
      }
      EOF
      }
      a=$(add dyn-a 'echo a-@NONCE@ > $out' "")
      # nix-upstream-output: what stands for the output of `dyn-a` in `dyn-e`
      a=''${a##*/}
      clear=nix-upstream-output:''${a%%-*}:dyn-a
      read -r hex _ < <(printf %s "$clear" | sha256sum)
      upstream=/$(nix hash convert --hash-algo sha256 --from base16 --to nix32 "$hex")
      e=$(add dyn-e "read -r x < $upstream; echo e-\$x > \$out" "\"$a\": {\"outputs\": [\"out\"], \"dynamicOutputs\": {}}")
      nix store submit-output "$e" out
    '' ];
  };
  made = builtins.outputOf producer.outPath "out";
  reads = name: input: derivation {
    inherit name;
    system = "@SYSTEM@";
    builder = "@SHELL@";
    args = [ "-c" "read -r x < ${input}; echo c-$x > $out" ];
  };
  # `dyn-e` has no such output
  missing = builtins.outputOf producer.outPath "lost";
  # It has a path before its build, and that path is a derivation that
  # no store holds.
  fixed = derivation {
    name = "dyn-fixed.drv";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    outputHashMode = "text";
    outputHashAlgo = "sha256";
    outputHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    args = [ "-c" "read -r x < ${missing}; echo $x > $out" ];
  };
in {
  c = reads "dyn-c" made;
  lost = reads "dyn-lost" missing;
  behind = reads "dyn-behind" (builtins.outputOf fixed.outPath "out");
  solo = derivation {
    name = "dyn-solo";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    __contentAddressed = true;
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
    args = [ "-c" "echo solo-@NONCE@ > $out" ];
  };
}
"#;

/// The farm builds the producer, the derivations it made, which only the
/// farm holds, and then the consumer, resolved with what they built.
#[test]
fn a_dynamic_derivation_builds_on_the_farm() {
    let Some(g) = start_with(Proxy::Local, None, CA) else {
        return;
    };
    let nix = e2e::resolved("nix");
    let text = DYNAMIC_NIX.replace("@NIX@", nix.parent().unwrap().to_str().unwrap());
    g.s.write("dynamic.nix", &text);
    let (out, text) = build_and_fetch(&g, "dynamic.nix", "c");
    assert!(text.starts_with("c-e-a-"), "{text}");
    let log = g.log();
    // the producer, `dyn-a`, `dyn-e` and `c`
    assert_eq!(log.matches("event=assigned ").count(), 4, "{log}");
    assert_eq!(out, nix_out_path(&g, "dynamic.nix", "c"));
}

/// `lost` reads an output that the dynamic derivation does not have. That
/// fails `lost` and `behind`, which is above such a reader: `c`, which reads
/// another output of the same derivation, and `solo` are built.
#[test]
fn a_missing_output_of_a_dynamic_derivation_fails_only_what_reads_it() {
    let Some(g) = start_with(Proxy::Local, None, CA) else {
        return;
    };
    let nix = e2e::resolved("nix");
    let text = DYNAMIC_NIX.replace("@NIX@", nix.parent().unwrap().to_str().unwrap());
    let file = g.s.write("dynamic.nix", &text);
    let roots = format!("with import {}; [ c lost behind solo ]", file.display());
    let o = g.build(&["--json", "--impure", "-E", &roots]);
    let err = stderr(&o);
    assert!(!o.status.success(), "{err}\n{}", g.log());
    let j: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {err}"));
    let outcomes = j["outcomes"].as_array().unwrap();
    let built = |name: &str| {
        let of = |o: &&Value| {
            o["drv"]
                .as_str()
                .unwrap()
                .ends_with(&format!("-{name}.drv"))
        };
        let o = outcomes
            .iter()
            .find(of)
            .unwrap_or_else(|| panic!("{name}: {j}"));
        (
            o["success"] == true,
            o["reason"].as_str().unwrap_or_default().to_string(),
        )
    };
    assert_eq!(outcomes.len(), 4, "{j}");
    assert!(built("dyn-c").0, "{j}");
    assert!(built("dyn-solo").0, "{j}");
    let (ok, reason) = built("dyn-lost");
    assert!(!ok && reason.contains("has no output 'lost'"), "{j}");
    let (ok, reason) = built("dyn-behind");
    assert!(!ok && reason.contains("dependency"), "{j}");
}

/// A failed build gives no output path, so what reads it is not built: in
/// the same round for a floating input, in no later round for the
/// consumer of a dynamic derivation.
#[test]
fn a_failed_floating_input_fails_what_reads_it() {
    let Some(g) = start_with(Proxy::Local, None, CA) else {
        return;
    };
    g.s.write(
        "bad.nix",
        r#"
let
  drv = name: script: extra: derivation ({
    inherit name;
    system = "@SYSTEM@";
    builder = "@SHELL@";
    args = [ "-c" script ];
  } // extra);
  ca = { __contentAddressed = true; outputHashMode = "recursive"; outputHashAlgo = "sha256"; };
  bad = drv "ca-bad" "echo broken-@NONCE@; exit 1" ca;
  maker = drv "ca-maker.drv" "echo no-derivation-@NONCE@; exit 1" (ca // { outputHashMode = "text"; });
in {
  top = drv "ca-top" "read -r x < ${bad}; echo $x > $out" { };
  dynamic = drv "ca-dynamic" "read -r x < ${builtins.outputOf maker.outPath "out"}; echo $x > $out" { };
}
"#,
    );
    for (attr, said) in [("top", "broken-"), ("dynamic", "no-derivation-")] {
        let o = g.build(&["--json", "bad.nix", "-A", attr]);
        let err = stderr(&o);
        assert!(!o.status.success(), "{attr}: {err}\n{}", g.log());
        assert!(err.contains(said), "{attr}: {err}");
        let j: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {err}"));
        let outcomes = j["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), 1, "{j}");
        assert_eq!(outcomes[0]["success"], false, "{j}");
        let reason = outcomes[0]["reason"].as_str().unwrap();
        assert!(reason.contains("dependency"), "{attr}: {reason}");
    }
    let log = g.log();
    assert_eq!(log.matches("event=assigned ").count(), 2, "{log}");
}
