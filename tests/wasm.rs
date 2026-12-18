//! Integration tests for deterministic `builtins.wasm` (`nix_eval_v1` ABI).

#![cfg(not(target_os = "wasi"))]

#[cfg(unix)]
use std::ffi::CString;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iets::builtins::wasm::WasmStats;
use iets::env::Env;
use iets::eval::{ErrorKind, EvalConfig, Evaluator};
use iets::print::print_ambiguous;
use iets::session::Session;
use iets::syntax::symbol::FxHashSet;
use iets::sys::path_to_internal;
use tempfile::TempDir;

fn write_wasm(dir: &Path, name: &str, wat_src: &str) -> PathBuf {
    let bytes = wat::parse_str(wat_src).expect("compile wat");
    let path = dir.join(name);
    fs::write(&path, bytes).expect("write wasm");
    path
}

/// `p` as a Nix path expression: a path literal cannot hold the colon of a
/// drive, so this goes through the evaluator's `/C:/...` form on Windows.
fn nix_path(p: &Path) -> String {
    let internal = String::from_utf8(path_to_internal(p)).expect("utf-8 path");
    // `${` in a temporary directory's name is text, not interpolation
    let quoted = serde_json::to_string(&internal).expect("json escape");
    format!("(/. + {})", quoted.replace("${", "\\${"))
}

/// `code` reads `x` from its root and returns the result as a one-byte CBOR
/// integer: the length read, or the negative error code.
const READ_CODE_WAT: &str = r#"(module
  (import "nix_eval_v1" "fs_read" (func $read (param i32 i32 i32 i32 i32) (result i64)))
  (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "x")
  (func (export "code") (param i32)
    (local $r i32)
    (local.set $r (i32.wrap_i64
      (call $read (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 64) (i32.const 16))))
    (i32.store8 (i32.const 32) (select (local.get $r)
      (i32.sub (i32.const 0x1f) (local.get $r))
      (i32.ge_s (local.get $r) (i32.const 0))))
    (call $out (i32.const 32) (i32.const 1))))"#;

fn eval_text(ev: &mut Evaluator, expr: &str) -> Result<String, String> {
    let w = ev
        .eval_string(expr, b"/")
        .and_then(|w| ev.force_deep(w))
        .map_err(|e| format!("{:?}: {}", e.kind, e.msg))?;
    let mut out = Vec::new();
    let mut seen = FxHashSet::default();
    print_ambiguous(ev, w, 0, &mut out, &mut seen, 0).expect("print");
    Ok(String::from_utf8(out).expect("utf8"))
}

fn fresh_ev(cache_dir: Option<&Path>, disk_memo: bool) -> Evaluator {
    let session = Session::new();
    if let Some(dir) = cache_dir {
        session.set_cache_dir(dir.to_str().unwrap());
    }
    EvalConfig::new()
        .session(session)
        .wasm_disk_cache(disk_memo)
        .build()
}

#[test]
fn echo_roundtrips_all_nix_types_and_preserves_string_context() {
    let tmp = TempDir::new().unwrap();
    let echo = write_wasm(
        tmp.path(),
        "echo.wasm",
        r#"(module
          (import "nix_eval_v1" "host_caps" (func $caps (result i64)))
          (import "nix_eval_v1" "input_read" (func $in (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 4)
          (global $inited (mut i32) (i32.const 0))
          (func (export "nix_init")
            (global.set $inited (i32.const 1)))
          (func (export "echo") (param $len i32)
            (local $half i32)
            (if (i64.ne (call $caps) (i64.const 0)) (then unreachable))
            (if (i32.ne (global.get $inited) (i32.const 1)) (then unreachable))
            (local.set $half (i32.div_u (local.get $len) (i32.const 2)))
            (if (i32.ne (call $in (i32.const 0) (i32.const 0) (local.get $half)) (i32.const 0))
              (then unreachable))
            (if (i32.ne (call $in
                  (local.get $half)
                  (local.get $half)
                  (i32.sub (local.get $len) (local.get $half)))
                (i32.const 0))
              (then unreachable))
            (if (i32.ne (call $in (i32.const 0) (local.get $len) (i32.const 1)) (i32.const -8))
              (then unreachable))
            (call $out (i32.const 0) (local.get $len))))"#,
    );

    let mut ev = fresh_ev(None, false);
    let expr = format!(
        r#"
        let
          drv = builtins.derivation {{
            name = "demo";
            system = "x86_64-linux";
            builder = "/bin/sh";
          }};
          res = builtins.wasm {{ path = {}; function = "echo"; }} {{
            i = -42;
            f = 3.5;
            b = true;
            n = null;
            s = "hi ${{drv}}";
            p = {};
            xs = [ 1 "two" [ false ] ];
          }};
        in {{
          ok = res.i == -42 && res.f == 3.5 && res.b && res.n == null && res.p == {};
          hasCtx = builtins.hasContext res.s;
          ctxMatch = builtins.getContext res.s == builtins.getContext "hi ${{drv}}";
          len = builtins.length res.xs;
        }}
        "#,
        nix_path(&echo),
        nix_path(tmp.path()),
        nix_path(tmp.path()),
    );
    let got = eval_text(&mut ev, &expr).expect("echo eval");
    assert_eq!(
        got,
        "{ ctxMatch = true; hasCtx = true; len = 3; ok = true; }"
    );
}

#[test]
fn call_spec_and_link_validation_enforce_nix_eval_v1_contract() {
    let tmp = TempDir::new().unwrap();
    let ok_mod = write_wasm(
        tmp.path(),
        "ok.wasm",
        r#"(module
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "\f6")
          (func (export "f") (param i32)
            (call $out (i32.const 0) (i32.const 1))))"#,
    );
    let wasi_mod = write_wasm(
        tmp.path(),
        "wasi.wasm",
        r#"(module
          (import "wasi_snapshot_preview1" "proc_exit" (func (param i32)))
          (memory (export "memory") 1)
          (func (export "f") (param i32)))"#,
    );
    let env_mod = write_wasm(
        tmp.path(),
        "env.wasm",
        r#"(module
          (import "env" "get_int" (func (param i32) (result i64)))
          (memory (export "memory") 1)
          (func (export "f") (param i32)))"#,
    );
    let no_mem_mod = write_wasm(
        tmp.path(),
        "nomem.wasm",
        r#"(module (func (export "f") (param i32)))"#,
    );

    let mut ev = fresh_ev(None, false);

    let err = eval_text(&mut ev, &format!("builtins.wasm {} 1", nix_path(&ok_mod))).unwrap_err();
    assert!(err.contains("must be an attribute set"), "{err}");

    let err = eval_text(
        &mut ev,
        r#"builtins.wasm { wat = "(module)"; function = "f"; } 1"#,
    )
    .unwrap_err();
    assert!(err.contains("unknown attribute 'wat'"), "{err}");

    let err = eval_text(
        &mut ev,
        &format!(
            r#"builtins.wasm {{ path = {}; function = ""; }} 1"#,
            nix_path(&ok_mod)
        ),
    )
    .unwrap_err();
    assert!(err.contains("must not be empty"), "{err}");

    let err = eval_text(
        &mut ev,
        &format!(
            r#"builtins.wasm {{ path = {}; function = "f"; }} (x: x)"#,
            nix_path(&ok_mod)
        ),
    )
    .unwrap_err();
    assert!(err.contains("cannot pass a Nix function"), "{err}");

    let err = eval_text(
        &mut ev,
        &format!(
            r#"builtins.wasm {{ path = {}; function = "f"; }} 1"#,
            nix_path(&wasi_mod)
        ),
    )
    .unwrap_err();
    assert!(err.contains("WASI is disabled"), "{err}");

    let err = eval_text(
        &mut ev,
        &format!(
            r#"builtins.wasm {{ path = {}; function = "f"; }} 1"#,
            nix_path(&env_mod)
        ),
    )
    .unwrap_err();
    assert!(
        err.contains("only 'nix_eval_v1' imports are allowed"),
        "{err}"
    );

    let err = eval_text(
        &mut ev,
        &format!(
            r#"builtins.wasm {{ path = {}; function = "f"; }} 1"#,
            nix_path(&no_mem_mod)
        ),
    )
    .unwrap_err();
    assert!(
        err.contains("does not export linear memory 'memory'"),
        "{err}"
    );
}

#[test]
fn output_throw_is_catchable_while_output_abort_and_traps_are_uncatchable() {
    let tmp = TempDir::new().unwrap();
    let errs = write_wasm(
        tmp.path(),
        "errs.wasm",
        r#"(module
          (import "nix_eval_v1" "input_read" (func $in (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $ok (param i32 i32)))
          (import "nix_eval_v1" "output_throw" (func $throw (param i32 i32)))
          (import "nix_eval_v1" "output_abort" (func $abort (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "bad input")
          (data (i32.const 32) "fatal bug")
          (data (i32.const 64) "\f6")
          (func (export "do_throw") (param i32)
            (call $throw (i32.const 0) (i32.const 9))
            (call $ok (i32.const 64) (i32.const 1)))
          (func (export "do_abort") (param i32)
            (call $abort (i32.const 32) (i32.const 9)))
          (func (export "do_trap") (param i32)
            unreachable)
          (func (export "no_output") (param i32))
          (func (export "double_output") (param i32)
            (call $ok (i32.const 64) (i32.const 1))
            (call $ok (i32.const 64) (i32.const 1)))
          (func (export "oob_ptr") (param i32)
            (drop (call $in (i32.const -16) (i32.const 0) (i32.const 1)))))"#,
    );

    let mut ev = fresh_ev(None, false);

    let res = eval_text(
        &mut ev,
        &format!(
            r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "do_throw"; }} null)"#,
            nix_path(&errs)
        ),
    )
    .expect("tryEval catches output_throw");
    assert_eq!(res, "{ success = false; value = false; }");

    let direct = ev
        .eval_string(
            &format!(
                r#"builtins.wasm {{ path = {}; function = "do_throw"; }} null"#,
                nix_path(&errs)
            ),
            b"/",
        )
        .unwrap_err();
    assert_eq!(direct.kind, ErrorKind::Throw);
    assert_eq!(direct.msg, "bad input");

    let abort_err = ev
        .eval_string(
            &format!(
                r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "do_abort"; }} null)"#,
                nix_path(&errs)
            ),
            b"/",
        )
        .unwrap_err();
    assert_eq!(abort_err.kind, ErrorKind::Abort);
    assert_eq!(abort_err.msg, "fatal bug");

    for func in ["do_trap", "no_output", "double_output", "oob_ptr"] {
        let e = ev
            .eval_string(
                &format!(
                    r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "{func}"; }} null)"#,
                    nix_path(&errs)
                ),
                b"/",
            )
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Eval, "{func}: {}", e.msg);
    }
}

#[test]
fn fs_stat_read_and_read_dir_cover_inline_staged_overflow_binary_and_symlinks() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("project");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(root.join("small.bin"), b"a\0b\xff").unwrap();
    let big_payload = vec![b'X'; 4096];
    fs::write(root.join("big.txt"), &big_payload).unwrap();
    fs::write(outside.join("secret.txt"), b"nope").unwrap();
    #[cfg(unix)]
    {
        symlink("small.bin", root.join("in_link")).unwrap();
        symlink(outside.join("secret.txt"), root.join("esc_link")).unwrap();
    }

    let fs_mod = write_wasm(
        tmp.path(),
        "fs_test.wasm",
        r#"(module
          (import "nix_eval_v1" "fs_stat" (func $stat (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "fs_read" (func $read (param i32 i32 i32 i32 i32) (result i64)))
          (import "nix_eval_v1" "fs_read_dir" (func $readdir (param i32 i32 i32 i32 i32) (result i64)))
          (import "nix_eval_v1" "transfer_take" (func $take (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 2)
          (data (i32.const 0)   "missing")
          (data (i32.const 16)  "small.bin")
          (data (i32.const 32)  "sub")
          (data (i32.const 48)  "big.txt")
          (data (i32.const 64)  "../outside")
          (data (i32.const 80)  "in_link")
          (data (i32.const 96)  "esc_link")
          (data (i32.const 112) "sub\5c..\5c..\5coutside\5csecret.txt")
          (data (i32.const 144) "c:x")
          (func (export "check") (param i32)
            (local $n i32)
            ;; stat checks
            (if (i32.ne (call $stat (i32.const 1) (i32.const 0) (i32.const 7)) (i32.const 0)) (then unreachable))
            (if (i32.ne (call $stat (i32.const 1) (i32.const 16) (i32.const 9)) (i32.const 1)) (then unreachable))
            (if (i32.ne (call $stat (i32.const 1) (i32.const 32) (i32.const 3)) (i32.const 2)) (then unreachable))
            (if (i32.ne (call $stat (i32.const 99) (i32.const 0) (i32.const 0)) (i32.const -6)) (then unreachable))
            (if (i32.ne (call $stat (i32.const 1) (i32.const 64) (i32.const 10)) (i32.const -5)) (then unreachable))
            ;; a `\` or `:` in a component is ERR_INVALID_PATH on every host, so Windows cannot leave the root
            (if (i64.ne (call $read (i32.const 1) (i32.const 112) (i32.const 28) (i32.const 256) (i32.const 16)) (i64.const -5)) (then unreachable))
            (if (i64.ne (call $read (i32.const 1) (i32.const 144) (i32.const 3) (i32.const 256) (i32.const 16)) (i64.const -5)) (then unreachable))
            ;; inline read of small.bin ("a\0b\xff", 4 bytes) into offset 256 (buf_len 16)
            (if (i64.ne (call $read (i32.const 1) (i32.const 16) (i32.const 9) (i32.const 256) (i32.const 16)) (i64.const 4)) (then unreachable))
            (if (i32.ne (i32.load8_u (i32.const 256)) (i32.const 97)) (then unreachable))
            (if (i32.ne (i32.load8_u (i32.const 257)) (i32.const 0)) (then unreachable))
            (if (i32.ne (i32.load8_u (i32.const 259)) (i32.const 255)) (then unreachable))
            ;; staged overflow read of big.txt (4096 bytes > buf_len 16), pulled via transfer_take
            (if (i64.ne (call $read (i32.const 1) (i32.const 48) (i32.const 7) (i32.const 256) (i32.const 16)) (i64.const 4096)) (then unreachable))
            (if (i32.ne (call $take (i32.const 1024) (i32.const 0) (i32.const 2048)) (i32.const 0)) (then unreachable))
            (if (i32.ne (call $take (i32.const 3072) (i32.const 2048) (i32.const 2048)) (i32.const 0)) (then unreachable))
            (if (i32.ne (i32.load8_u (i32.const 1024)) (i32.const 88)) (then unreachable))
            (if (i32.ne (i32.load8_u (i32.const 5119)) (i32.const 88)) (then unreachable))
            ;; reading a directory returns ERR_NOT_FILE (-2); readdir on a file returns ERR_NOT_DIR (-3)
            (if (i64.ne (call $read (i32.const 1) (i32.const 32) (i32.const 3) (i32.const 256) (i32.const 16)) (i64.const -2)) (then unreachable))
            (if (i64.ne (call $readdir (i32.const 1) (i32.const 16) (i32.const 9) (i32.const 256) (i32.const 16)) (i64.const -3)) (then unreachable))
            ;; readdir of root ("") into offset 8192 and emit as Nix attrset
            (local.set $n (i32.wrap_i64 (call $readdir (i32.const 1) (i32.const 0) (i32.const 0) (i32.const 8192) (i32.const 4096))))
            (if (i32.le_s (local.get $n) (i32.const 0)) (then unreachable))
            (call $out (i32.const 8192) (local.get $n)))
          ;; symlink checks (in_link ok; esc_link denied -4; lstat sees 3), then `true`
          (func (export "links") (param i32)
            (if (i32.ne (call $stat (i32.const 1) (i32.const 80) (i32.const 7)) (i32.const 3)) (then unreachable))
            (if (i64.ne (call $read (i32.const 1) (i32.const 80) (i32.const 7) (i32.const 256) (i32.const 16)) (i64.const 4)) (then unreachable))
            (if (i64.ne (call $read (i32.const 1) (i32.const 96) (i32.const 8) (i32.const 256) (i32.const 16)) (i64.const -4)) (then unreachable))
            (i32.store8 (i32.const 8192) (i32.const 0xf5))
            (call $out (i32.const 8192) (i32.const 1))))"#,
    );

    let mut ev = fresh_ev(None, false);
    let call = |function: &str| {
        format!(
            r#"builtins.wasm {{ path = {}; function = "{function}"; }} {}"#,
            nix_path(&fs_mod),
            nix_path(&root),
        )
    };
    let got = eval_text(&mut ev, &call("check")).expect("fs checks");
    // Windows CI makes no symlinks
    let want = if cfg!(unix) {
        r#"{ "big.txt" = 1; esc_link = 3; in_link = 3; "small.bin" = 1; sub = 2; }"#
    } else {
        r#"{ "big.txt" = 1; "small.bin" = 1; sub = 2; }"#
    };
    assert_eq!(got, want);
    if cfg!(unix) {
        let got = eval_text(&mut ev, &call("links")).expect("symlink checks");
        assert_eq!(got, "true");
    }
}

/// A module path that names a FIFO fails as `readFile` of it does, without
/// waiting for a writer.
#[cfg(unix)]
#[test]
fn a_fifo_as_the_module_fails_without_waiting_for_a_writer() {
    let tmp = TempDir::new().unwrap();
    let fifo = tmp.path().join("plugin.wasm");
    let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "fifo");
    let mut ev = fresh_ev(None, false);
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "f"; }} null"#,
        nix_path(&fifo)
    );
    let err = eval_text(&mut ev, &expr).unwrap_err();
    assert!(err.contains("not a regular file"), "{err}");
}

#[test]
fn memory_grow_past_256_mib_returns_minus_one_deterministically() {
    let tmp = TempDir::new().unwrap();
    let grow_mod = write_wasm(
        tmp.path(),
        "grow.wasm",
        r#"(module
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (func (export "try_grow") (param i32)
            (if (i32.eq (memory.grow (i32.const 4097)) (i32.const -1))
              (then
                (i32.store8 (i32.const 0) (i32.const 0xf5))
                (call $out (i32.const 0) (i32.const 1)))
              (else
                (i32.store8 (i32.const 0) (i32.const 0xf4))
                (call $out (i32.const 0) (i32.const 1))))))"#,
    );

    let mut ev = fresh_ev(None, false);
    let got = eval_text(
        &mut ev,
        &format!(
            r#"builtins.wasm {{ path = {}; function = "try_grow"; }} null"#,
            nix_path(&grow_mod)
        ),
    )
    .expect("memory.grow returns -1");
    assert_eq!(got, "true");
}

#[test]
fn memoization_replays_warnings_invalidates_on_fs_changes_and_separates_roots() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let dir_a = tmp.path().join("a");
    let dir_b = tmp.path().join("b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    let val_a = dir_a.join("val.txt");
    let val_b = dir_b.join("val.txt");
    fs::write(&val_a, b"A").unwrap();
    fs::write(&val_b, b"B").unwrap();
    let old = SystemTime::now() - Duration::from_secs(10);
    fs::File::options()
        .write(true)
        .open(&val_a)
        .unwrap()
        .set_modified(old)
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&val_b)
        .unwrap()
        .set_modified(old)
        .unwrap();

    let reader = write_wasm(
        tmp.path(),
        "reader.wasm",
        r#"(module
          (import "nix_eval_v1" "fs_read" (func $read (param i32 i32 i32 i32 i32) (result i64)))
          (import "nix_eval_v1" "warn" (func $warn (param i32 i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "val.txt")
          (data (i32.const 16) "read-ok")
          (func (export "read_one") (param i32)
            (call $warn (i32.const 16) (i32.const 7))
            (i32.store8 (i32.const 64) (i32.const 0x61))
            (if (i64.ne (call $read (i32.const 1) (i32.const 0) (i32.const 7) (i32.const 65) (i32.const 1)) (i64.const 1))
              (then unreachable))
            (call $out (i32.const 64) (i32.const 2))))"#,
    );

    let expr = format!(
        r#"let f = builtins.wasm {{ path = {}; function = "read_one"; }}; in [ (f {}) (f {}) (f {}) ]"#,
        nix_path(&reader),
        nix_path(&dir_a),
        nix_path(&dir_b),
        nix_path(&dir_a),
    );

    let mut ev1 = fresh_ev(Some(&cache), true);
    assert_eq!(eval_text(&mut ev1, &expr).unwrap(), r#"[ "A" "B" "A" ]"#);
    let s1 = ev1.wasm_stats();
    assert_eq!(
        (s1.calls, s1.cache_misses, s1.cache_hits, s1.disk_hits),
        (3, 2, 1, 0)
    );

    // Run 2 via CLI binary to confirm warnings replay on disk hits too.
    let bin = env!("CARGO_BIN_EXE_iets");
    let out = Command::new(bin)
        .args([
            "eval",
            "--strict",
            "--impure",
            "--no-tracing-cache",
            "--cache-dir",
            cache.to_str().unwrap(),
            "-E",
            &expr,
        ])
        .env("IETS_STATS", "1")
        .output()
        .expect("run iets");
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err_txt = String::from_utf8_lossy(&out.stderr);
    assert!(err_txt.contains("hits=3 (disk=2)"), "{err_txt}");
    assert_eq!(err_txt.matches("read-ok").count(), 3, "{err_txt}");

    // Mutating dir_a/val.txt invalidates dir_a while dir_b stays a disk hit.
    fs::write(&val_a, b"Z").unwrap();
    let mut ev3 = fresh_ev(Some(&cache), true);
    assert_eq!(eval_text(&mut ev3, &expr).unwrap(), r#"[ "Z" "B" "Z" ]"#);
    let s3 = ev3.wasm_stats();
    assert_eq!(
        (s3.calls, s3.cache_misses, s3.cache_hits, s3.disk_hits),
        (3, 1, 2, 1)
    );
}

#[test]
fn memoizes_catchable_output_throw_and_invalidates_negative_stat() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let root = tmp.path().join("proj");
    fs::create_dir_all(&root).unwrap();

    let probe = write_wasm(
        tmp.path(),
        "probe.wasm",
        r#"(module
          (import "nix_eval_v1" "fs_stat" (func $stat (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $ok (param i32 i32)))
          (import "nix_eval_v1" "output_throw" (func $throw (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "opt.toml")
          (data (i32.const 16) "missing opt.toml")
          (func (export "require_opt") (param i32)
            (if (i32.eq (call $stat (i32.const 1) (i32.const 0) (i32.const 8)) (i32.const 0))
              (then (call $throw (i32.const 16) (i32.const 16))))
            (i32.store8 (i32.const 64) (i32.const 0xf5))
            (call $ok (i32.const 64) (i32.const 1))))"#,
    );

    let expr = format!(
        r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "require_opt"; }} {})"#,
        nix_path(&probe),
        nix_path(&root),
    );

    // Run 1 misses and caches the catchable throw + negative stat.
    let mut ev1 = fresh_ev(Some(&cache), true);
    assert_eq!(
        eval_text(&mut ev1, &expr).unwrap(),
        "{ success = false; value = false; }"
    );
    assert_eq!(ev1.wasm_stats().cache_misses, 1);

    // Run 2 hits the cached throw on disk!
    let mut ev2 = fresh_ev(Some(&cache), true);
    assert_eq!(
        eval_text(&mut ev2, &expr).unwrap(),
        "{ success = false; value = false; }"
    );
    assert_eq!(ev2.wasm_stats().disk_hits, 1);

    // Creating opt.toml invalidates the negative stat observation.
    fs::write(root.join("opt.toml"), b"x = 1").unwrap();
    let mut ev3 = fresh_ev(Some(&cache), true);
    assert_eq!(
        eval_text(&mut ev3, &expr).unwrap(),
        "{ success = true; value = true; }"
    );
    assert_eq!(ev3.wasm_stats().cache_misses, 1);
}

/// A failed `fs_read` is memoized with a stat that agrees with its error, and
/// misses once the path changes.
#[test]
fn a_failed_read_is_memoized_until_the_path_changes() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let root = tmp.path().join("proj");
    fs::create_dir_all(&root).unwrap();
    let code = write_wasm(tmp.path(), "code.wasm", READ_CODE_WAT);
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "code"; }} {}"#,
        nix_path(&code),
        nix_path(&root),
    );
    let disk_hits = |want: &str| {
        let mut ev = fresh_ev(Some(&cache), true);
        assert_eq!(eval_text(&mut ev, &expr).unwrap(), want);
        ev.wasm_stats().disk_hits
    };
    assert_eq!(disk_hits("-1"), 0);
    assert_eq!(disk_hits("-1"), 1);
    fs::create_dir(root.join("x")).unwrap();
    assert_eq!(disk_hits("-2"), 0);
    assert_eq!(disk_hits("-2"), 1);
    fs::remove_dir(root.join("x")).unwrap();
    fs::write(root.join("x"), b"abcd").unwrap();
    assert_eq!(disk_hits("4"), 0);
}

/// A path past the limit fails before it is checked or resolved: a NUL byte
/// would otherwise make it `ERR_INVALID_PATH`.
#[test]
fn a_path_past_the_limit_fails_before_it_is_resolved() {
    let tmp = TempDir::new().unwrap();
    let long = write_wasm(
        tmp.path(),
        "long.wasm",
        r#"(module
          (import "nix_eval_v1" "fs_stat" (func $stat (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (func (export "stat") (param i32)
            (i32.store8 (i32.const 0)
              (i32.sub (i32.const 0x1f) (call $stat (i32.const 1) (i32.const 16) (i32.const 4097))))
            (call $out (i32.const 0) (i32.const 1))))"#,
    );
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "stat"; }} {}"#,
        nix_path(&long),
        nix_path(tmp.path()),
    );
    let mut ev = fresh_ev(None, false);
    assert_eq!(eval_text(&mut ev, &expr).unwrap(), "-7");
}

/// A memo hit holds only while the root leads where it did: through a root
/// that now leads elsewhere, the same file can be out of it.
#[cfg(unix)]
#[test]
fn a_memo_hit_needs_the_root_to_lead_where_it_did() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let (a, c, root) = (
        tmp.path().join("a"),
        tmp.path().join("c"),
        tmp.path().join("root"),
    );
    fs::create_dir(&a).unwrap();
    fs::create_dir(&c).unwrap();
    fs::write(a.join("x"), b"abcd").unwrap();
    let old = SystemTime::now() - Duration::from_secs(10);
    let file = fs::File::options().write(true).open(a.join("x")).unwrap();
    file.set_modified(old).unwrap();
    // below the root `a`, out of the root `c`
    symlink(a.join("x"), c.join("x")).unwrap();
    symlink(&a, &root).unwrap();
    let code = write_wasm(tmp.path(), "code.wasm", READ_CODE_WAT);
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "code"; }} {}"#,
        nix_path(&code),
        nix_path(&root),
    );
    let disk_hits = |want: &str| {
        let mut ev = fresh_ev(Some(&cache), true);
        assert_eq!(eval_text(&mut ev, &expr).unwrap(), want);
        ev.wasm_stats().disk_hits
    };
    assert_eq!(disk_hits("4"), 0);
    assert_eq!(disk_hits("4"), 1);
    fs::remove_file(&root).unwrap();
    symlink(&c, &root).unwrap();
    assert_eq!(disk_hits("-4"), 0);
}

#[test]
fn output_path_joining_and_parallel_evaluation_work_cleanly() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a.txt"), b"ok").unwrap();

    // Emits CBOR Tag 40000 [1, "a.txt"]: d9 9c40 82 01 65 "a.txt"
    let joiner = write_wasm(
        tmp.path(),
        "join.wasm",
        r#"(module
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "\d9\9c\40\82\01\65a.txt")
          (func (export "join") (param i32)
            (call $out (i32.const 0) (i32.const 11))))"#,
    );

    let expr = format!(
        r#"
        let f = builtins.wasm {{ path = {}; function = "join"; }};
        in builtins.genList (i: builtins.readFile (f {{ r = {}; n = i; }})) 16
        "#,
        nix_path(&joiner),
        nix_path(&root),
    );
    let bin = env!("CARGO_BIN_EXE_iets");
    let out = Command::new(bin)
        .args([
            "eval",
            "--strict",
            "--impure",
            "--workers",
            "4",
            "--no-cache",
            "-E",
            &expr,
        ])
        .output()
        .expect("run iets parallel");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        r#"[ "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" ]"#
    );
}

fn set_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// Entries under `<cache>/wasm-memo`, sorted by relative path.
fn memo_entries(cache: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let memo = cache.join("wasm-memo");
    let mut out = Vec::new();
    for shard in fs::read_dir(&memo).into_iter().flatten().flatten() {
        if !shard.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for entry in fs::read_dir(shard.path()).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_file() {
                let bytes = fs::read(&path).unwrap();
                out.push((path.strip_prefix(&memo).unwrap().to_path_buf(), bytes));
            }
        }
    }
    out.sort();
    out
}

fn eval_cached(
    expr: &str,
    cache: &Path,
    base: Option<&Path>,
    read_only: bool,
) -> (String, WasmStats) {
    let session = Session::with_env(Env::isolated());
    session.set_cache_dir(cache.to_str().unwrap());
    if let Some(base) = base {
        session.set_cache_base_dir(base.to_str().unwrap());
    }
    if read_only {
        session.set_cache_read_only();
    }
    let _entered = session.enter();
    let mut ev = EvalConfig::new().session(session).build();
    let got = eval_text(&mut ev, expr).expect("eval ok");
    (got, ev.wasm_stats())
}

const READ_SHORT_FILE_WAT: &str = r#"(module
  (import "nix_eval_v1" "fs_read" (func $read (param i32 i32 i32 i32 i32) (result i64)))
  (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "val.txt")
  (func (export "read_val") (param i32)
    (local $n i32)
    ;; Read val.txt (<= 23 bytes) into offset 65 and prefix CBOR tstr header 0x60 | n at 64.
    (local.set $n
      (i32.wrap_i64
        (call $read (i32.const 1) (i32.const 0) (i32.const 7) (i32.const 65) (i32.const 23))))
    (if (i32.lt_s (local.get $n) (i32.const 0)) (then unreachable))
    (i32.store8 (i32.const 64) (i32.or (i32.const 0x60) (local.get $n)))
    (call $out (i32.const 64) (i32.add (local.get $n) (i32.const 1)))))"#;

/// `wasm-memo` reads `--cache-base-dir` on a miss and never writes it: a
/// read-only run writes nowhere, and a writable one puts the refreshed entry
/// in `--cache-dir` only.
#[test]
fn wasm_memo_respects_cache_read_only_and_base_dir() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path().join("base");
    let overlay = tmp.path().join("overlay");
    let root = tmp.path().join("proj");
    fs::create_dir_all(&root).unwrap();
    let data = root.join("val.txt");
    fs::write(&data, b"from-base-wasm").unwrap();
    set_mtime(&data, 1_600_000_000);
    let mod_path = write_wasm(tmp.path(), "reader.wasm", READ_SHORT_FILE_WAT);
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "read_val"; }} {}"#,
        nix_path(&mod_path),
        nix_path(&root),
    );
    let run = |cache: &Path, base: Option<&Path>, read_only: bool| {
        eval_cached(&expr, cache, base, read_only)
    };

    // Seed base with an entry old enough that a touch on read would show.
    assert_eq!(run(&base, None, false).0, "\"from-base-wasm\"");
    let base_before = memo_entries(&base);
    assert_eq!(base_before.len(), 1);
    let seeded = base.join("wasm-memo").join(&base_before[0].0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    set_mtime(&seeded, now.as_secs() - 3 * 86_400);
    let mtime = || fs::metadata(&seeded).unwrap().modified().unwrap();
    let seeded_at = mtime();

    // Changed stat: read-only run hits base and writes neither wasm-memo nor wasmtime.
    set_mtime(&data, 1_650_000_000);
    let (out, stats) = run(&overlay, Some(&base), true);
    assert_eq!((out.as_str(), stats.disk_hits), ("\"from-base-wasm\"", 1));
    assert!(!overlay.join("wasm-memo").exists());
    assert!(!overlay.join("wasmtime").exists());
    assert_eq!(memo_entries(&base), base_before);
    assert_eq!(mtime(), seeded_at);

    // Writable run puts the refreshed entry in overlay only and leaves base untouched.
    let (out, stats) = run(&overlay, Some(&base), false);
    assert_eq!((out.as_str(), stats.disk_hits), ("\"from-base-wasm\"", 1));
    let overlay_entries = memo_entries(&overlay);
    assert_eq!(overlay_entries.len(), 1);
    assert_eq!(overlay_entries[0].0, base_before[0].0);
    assert_ne!(overlay_entries[0].1, base_before[0].1);
    assert_eq!(memo_entries(&base), base_before);
    assert_eq!(mtime(), seeded_at);

    // Read-only over primary alone hits without touching mtime.
    let entry = overlay.join("wasm-memo").join(&overlay_entries[0].0);
    set_mtime(&entry, now.as_secs() - 3 * 86_400);
    let entry_at = fs::metadata(&entry).unwrap().modified().unwrap();
    let (out, stats) = run(&overlay, None, true);
    let hits = if cfg!(windows) { 0 } else { 1 };
    assert_eq!(
        (out.as_str(), stats.disk_hits),
        ("\"from-base-wasm\"", hits)
    );
    assert_eq!(memo_entries(&overlay), overlay_entries);
    assert_eq!(fs::metadata(&entry).unwrap().modified().unwrap(), entry_at);
}

/// The `cache-read-only` setting (`IETS_CACHE_READ_ONLY=1`) keeps compiled
/// Wasmtime modules in memory only.
#[test]
fn the_read_only_setting_keeps_compiled_modules_in_memory() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let mod_path = write_wasm(
        tmp.path(),
        "id.wasm",
        r#"(module
          (import "nix_eval_v1" "input_read" (func $in (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (func (export "id") (param $len i32)
            (drop (call $in (i32.const 0) (i32.const 0) (local.get $len)))
            (call $out (i32.const 0) (local.get $len))))"#,
    );
    let session = Session::with_env(Env::isolated().with([("IETS_CACHE_READ_ONLY", "1")]));
    let entered = session.enter();
    let _ = session.settings();
    drop(entered);
    session.set_cache_dir(cache.to_str().unwrap());
    let _entered = session.enter();
    let mut ev = EvalConfig::new().session(session).build();
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "id"; }} 1"#,
        nix_path(&mod_path),
    );
    assert_eq!(eval_text(&mut ev, &expr).unwrap(), "1");
    assert!(!cache.join("wasmtime").exists());
}

/// A `--cache-dir` that is also `--cache-base-dir` is the base, which
/// nothing writes: Wasmtime's disk cache stays out of it in a writable run.
#[test]
fn wasmtime_does_not_cache_into_a_cache_dir_that_is_the_base() {
    let tmp = TempDir::new().unwrap();
    let shared = tmp.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let mod_path = write_wasm(tmp.path(), "code.wasm", READ_CODE_WAT);
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "code"; }} {}"#,
        nix_path(&mod_path),
        nix_path(tmp.path()),
    );
    let (got, _) = eval_cached(&expr, &shared, Some(&shared), false);
    assert_eq!(got, "-1");
    assert!(!shared.join("wasmtime").exists());
}

/// A stale entry in `--cache-dir` does not hide a matching entry in
/// `--cache-base-dir`, and a hash-refreshed hit replaces the stale primary entry.
#[test]
fn a_stale_primary_entry_does_not_hide_the_base() {
    let tmp = TempDir::new().unwrap();
    let (base, primary) = (tmp.path().join("base"), tmp.path().join("primary"));
    let root = tmp.path().join("proj");
    fs::create_dir_all(&root).unwrap();
    let data = root.join("val.txt");
    let mod_path = write_wasm(tmp.path(), "reader.wasm", READ_SHORT_FILE_WAT);
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "read_val"; }} {}"#,
        nix_path(&mod_path),
        nix_path(&root),
    );

    // Primary learns old bytes; base learns new bytes.
    fs::write(&data, b"old").unwrap();
    assert_eq!(eval_cached(&expr, &primary, None, false).0, r#""old""#);
    fs::write(&data, b"new-bytes").unwrap();
    set_mtime(&data, 1_600_000_000);
    assert_eq!(eval_cached(&expr, &base, None, false).0, r#""new-bytes""#);

    // Changed stat triggers a hash-refreshed hit on base and updates primary.
    set_mtime(&data, 1_650_000_000);
    let (out, stats) = eval_cached(&expr, &primary, Some(&base), false);
    assert_eq!(out, r#""new-bytes""#);
    assert_eq!((stats.disk_hits, stats.cache_misses), (1, 0));

    // Primary alone now serves the refreshed entry.
    let (out, stats) = eval_cached(&expr, &primary, None, false);
    assert_eq!(out, r#""new-bytes""#);
    assert_eq!((stats.disk_hits, stats.cache_misses), (1, 0));
}
