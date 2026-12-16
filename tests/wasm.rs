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
use std::time::{Duration, SystemTime};

use iets::eval::{ErrorKind, EvalConfig, Evaluator};
use iets::print::print_ambiguous;
use iets::session::Session;
use iets::syntax::symbol::FxHashSet;
use iets_e2e::hermetic::{Iets, bin, nix_path, ok, stderr, stdout};
use rstest::rstest;
use tempfile::TempDir;

fn write_wasm(dir: &Path, name: &str, wat_src: &str) -> PathBuf {
    let bytes = wat::parse_str(wat_src).expect("compile wat");
    let path = dir.join(name);
    fs::write(&path, bytes).expect("write wasm");
    path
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
          (import "nix_eval_v1" "input_read" (func $in (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 4)
          (global $inited (mut i32) (i32.const 0))
          (func (export "nix_init")
            (global.set $inited (i32.const 1)))
          (func (export "echo") (param $len i32)
            (local $half i32)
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
          (func (export "ok_diverges") (param i32)
            (call $ok (i32.const 64) (i32.const 1))
            (i32.store8 (i32.const 64) (i32.const 0xf5))
            unreachable)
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

    // output_ok terminates immediately; later writes and traps never execute.
    assert_eq!(
        eval_text(
            &mut ev,
            &format!(
                r#"builtins.wasm {{ path = {}; function = "ok_diverges"; }} null"#,
                nix_path(&errs)
            ),
        )
        .unwrap(),
        "null"
    );

    // The start function can end the call before the export runs.
    let start = write_wasm(
        tmp.path(),
        "start.wasm",
        r#"(module
          (import "nix_eval_v1" "output_ok" (func $ok (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "\f5")
          (func $start (call $ok (i32.const 0) (i32.const 1)))
          (start $start)
          (func (export "f") (param i32) unreachable))"#,
    );
    assert_eq!(
        eval_text(
            &mut ev,
            &format!(
                r#"builtins.wasm {{ path = {}; function = "f"; }} null"#,
                nix_path(&start)
            ),
        )
        .unwrap(),
        "true"
    );

    for func in ["do_trap", "no_output", "oob_ptr"] {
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

#[rstest]
#[case::memory_past_512_mib("1", "(memory.grow (i32.const 8192))")]
#[case::memory_past_its_maximum("1 1", "(memory.grow (i32.const 1))")]
#[case::table_past_its_maximum("1", "(table.grow (ref.null func) (i32.const 1))")]
#[case::table_past_both_limits("1", "(table.grow (ref.null func) (i32.const 200000))")]
fn growth_past_a_limit_returns_minus_one(#[case] memory: &str, #[case] grow: &str) {
    let tmp = TempDir::new().unwrap();
    let grow_mod = write_wasm(
        tmp.path(),
        "grow.wasm",
        &r#"(module
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") MEMORY)
          (table 1 1 funcref)
          (func (export "try_grow") (param i32)
            (if (i32.eq GROW (i32.const -1))
              (then
                (i32.store8 (i32.const 0) (i32.const 0xf5))
                (call $out (i32.const 0) (i32.const 1)))
              (else
                (i32.store8 (i32.const 0) (i32.const 0xf4))
                (call $out (i32.const 0) (i32.const 1))))))"#
            .replace("MEMORY", memory)
            .replace("GROW", grow),
    );

    let mut ev = fresh_ev(None, false);
    let got = eval_text(
        &mut ev,
        &format!(
            r#"builtins.wasm {{ path = {}; function = "try_grow"; }} null"#,
            nix_path(&grow_mod)
        ),
    )
    .expect("growth returns -1");
    assert_eq!(got, "true");
}

#[rstest]
fn a_module_that_fails_to_start_still_prints_its_warnings(bin: Iets) {
    let tmp = TempDir::new().unwrap();
    let module = write_wasm(
        tmp.path(),
        "start.wasm",
        r#"(module
          (import "nix_eval_v1" "warn" (func $warn (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "starting")
          (func $start (call $warn (i32.const 0) (i32.const 8)) unreachable)
          (start $start)
          (func (export "f") (param i32)))"#,
    );
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "f"; }} null"#,
        nix_path(&module)
    );
    let out = bin
        .cmd()
        .args(["eval", "--impure", "--no-cache", "-E", &expr])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("function 'f': starting"), "{err}");
}

#[rstest]
fn memoization_replays_warnings_invalidates_on_fs_changes_and_separates_roots(bin: Iets) {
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
    let out = ok(bin
        .cmd()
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
        .env("IETS_STATS", "1"));
    let err_txt = stderr(&out);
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

/// "Not found" holds only while the missing name would still be in the root:
/// a directory above it can become a link that leads out.
#[cfg(unix)]
#[test]
fn a_missing_path_is_denied_once_a_link_above_it_leads_out() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
    fs::create_dir_all(root.join("d")).unwrap();
    fs::create_dir(&outside).unwrap();
    let wat = READ_CODE_WAT
        .replace(
            r#"(data (i32.const 0) "x")"#,
            r#"(data (i32.const 0) "d/x")"#,
        )
        .replace(
            "(i32.const 1) (i32.const 64)",
            "(i32.const 3) (i32.const 64)",
        );
    let code = write_wasm(tmp.path(), "code.wasm", &wat);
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
    fs::remove_dir(root.join("d")).unwrap();
    symlink(&outside, root.join("d")).unwrap();
    assert_eq!(disk_hits("-4"), 0);
}

#[rstest]
fn output_path_joining_and_parallel_evaluation_work_cleanly(bin: Iets) {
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
    let out = ok(bin.cmd().args([
        "eval",
        "--strict",
        "--impure",
        "--workers",
        "4",
        "--no-cache",
        "-E",
        &expr,
    ]));
    assert_eq!(
        stdout(&out).trim(),
        r#"[ "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" "ok" ]"#
    );
}

#[test]
fn enforces_feature_allowlist_table_cap_bounds_and_terminal_rules() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("file"), b"hi").unwrap();

    // Proposals outside nix_eval_v1 are rejected at compile time.
    let rejected = [
        (
            "multi_mem.wasm",
            r#"(module (memory (export "memory") 1) (memory 1) (func (export "f") (param i32)))"#,
        ),
        (
            "tail_call.wasm",
            r#"(module (memory (export "memory") 1)
                 (func $g) (func (export "f") (param i32) (return_call $g)))"#,
        ),
        (
            "ext_const.wasm",
            r#"(module (memory (export "memory") 1)
                 (global i32 (i32.add (i32.const 1) (i32.const 2)))
                 (func (export "f") (param i32)))"#,
        ),
        (
            "host_caps.wasm",
            r#"(module
                 (import "nix_eval_v1" "host_caps" (func (result i64)))
                 (memory (export "memory") 1)
                 (func (export "f") (param i32)))"#,
        ),
        (
            "func_refs.wasm",
            r#"(module (type $t (func))
                 (memory (export "memory") 1)
                 (func (export "f") (param i32) (drop (ref.null $t))))"#,
        ),
        (
            "big_table.wasm",
            r#"(module (memory (export "memory") 1)
                 (table 100001 funcref) (func (export "f") (param i32)))"#,
        ),
        (
            "table_grow_over.wasm",
            r#"(module
                 (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
                 (memory (export "memory") 1)
                 (table 10 funcref)
                 (data (i32.const 0) "\f5")
                 (func (export "f") (param i32)
                   (drop (table.grow (ref.null func) (i32.const 100000)))
                   (call $out (i32.const 0) (i32.const 1))))"#,
        ),
    ];
    let mut ev = fresh_ev(None, false);
    let eval_err = |ev: &mut Evaluator, expr: &str| {
        ev.eval_string(expr, b"/")
            .and_then(|w| ev.force_deep(w))
            .expect_err(expr)
    };
    for (name, wat) in rejected {
        let p = write_wasm(tmp.path(), name, wat);
        let expr = format!(
            r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "f"; }} null)"#,
            nix_path(&p)
        );
        let err = eval_err(&mut ev, &expr);
        assert_eq!(err.kind, ErrorKind::Eval, "{name}: {err:?}");
    }

    // bulk-memory, reference-types, and fixed-width simd128 stay enabled, and
    // `toString` taint is accepted as a plain string.
    let bulk = write_wasm(
        tmp.path(),
        "bulk.wasm",
        r#"(module
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (table 1 funcref)
          (func (export "f") (param i32)
            (local $v v128)
            (local.set $v (i32x4.add (i32x4.splat (i32.const 3)) (i32x4.splat (i32.const 4))))
            (if (i32.ne (i32x4.extract_lane 2 (local.get $v)) (i32.const 7)) (then unreachable))
            (if (i32.ne (table.grow (ref.null func) (i32.const 2)) (i32.const 1)) (then unreachable))
            (memory.fill (i32.const 0) (i32.const 0xf5) (i32.const 1))
            (call $out (i32.const 0) (i32.const 1))))"#,
    );
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "f"; }} (toString {})"#,
        nix_path(&bulk),
        nix_path(&root)
    );
    assert_eq!(eval_text(&mut ev, &expr).unwrap(), "true");

    // Input depth > 256 is catchable by builtins.tryEval.
    let deep_expr = format!(
        r#"let nest = n: if n == 0 then null else [ (nest (n - 1)) ];
           in (builtins.tryEval (builtins.wasm {{ path = {}; function = "f"; }} (nest 260))).success"#,
        nix_path(&bulk)
    );
    assert_eq!(eval_text(&mut ev, &deep_expr).unwrap(), "false");

    // output_ok diverges before a trailing output_throw; OOB guest pointers trap
    // even when the call would otherwise return an error code.
    let traps = write_wasm(
        tmp.path(),
        "traps.wasm",
        r#"(module
          (import "nix_eval_v1" "input_read" (func $in (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "fs_read" (func $read (param i32 i32 i32 i32 i32) (result i64)))
          (import "nix_eval_v1" "fs_read_dir" (func $rd (param i32 i32 i32 i32 i32) (result i64)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (import "nix_eval_v1" "output_throw" (func $throw (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "\f6")
          (data (i32.const 16) "file/sub")
          (func (export "ok_then_throw") (param i32)
            (call $out (i32.const 0) (i32.const 1))
            (call $throw (i32.const 16) (i32.const 4)))
          (func (export "oob_in") (param i32)
            (drop (call $in (i32.const 65536) (i32.const 999) (i32.const 4)))
            (call $out (i32.const 0) (i32.const 1)))
          (func (export "oob_read_buf") (param i32)
            (drop (call $read (i32.const 1) (i32.const 16) (i32.const 8) (i32.const 65530) (i32.const 16)))
            (call $out (i32.const 0) (i32.const 1)))
          (func (export "oob_load") (param i32)
            (drop (i32.load (i32.const 131072)))
            (call $out (i32.const 0) (i32.const 1)))
          (func $emit_neg (param $r i32)
            (i32.store8 (i32.const 64) (i32.sub (i32.const 0x1f) (local.get $r)))
            (call $out (i32.const 64) (i32.const 1)))
          (func (export "rd_file") (param i32)
            (call $emit_neg (i32.wrap_i64
              (call $rd (i32.const 1) (i32.const 16) (i32.const 4) (i32.const 128) (i32.const 16)))))
          (func (export "rd_file_sub") (param i32)
            (call $emit_neg (i32.wrap_i64
              (call $rd (i32.const 1) (i32.const 16) (i32.const 8) (i32.const 128) (i32.const 16))))))"#,
    );
    assert_eq!(
        eval_text(
            &mut ev,
            &format!(
                r#"builtins.wasm {{ path = {}; function = "ok_then_throw"; }} {}"#,
                nix_path(&traps),
                nix_path(&root)
            ),
        )
        .unwrap(),
        "null"
    );
    for func in ["oob_in", "oob_read_buf"] {
        let expr = format!(
            r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "{func}"; }} {})"#,
            nix_path(&traps),
            nix_path(&root)
        );
        let err = eval_err(&mut ev, &expr);
        assert_eq!(err.kind, ErrorKind::Eval, "{func}: {err:?}");
    }

    // fs_read_dir distinguishes an existing non-directory (-3) from a missing
    // path beneath a non-directory ancestor (-1).
    let rd = |func: &str| {
        format!(
            r#"builtins.wasm {{ path = {}; function = "{func}"; }} {}"#,
            nix_path(&traps),
            nix_path(&root)
        )
    };
    assert_eq!(eval_text(&mut ev, &rd("rd_file")).unwrap(), "-3");
    assert_eq!(eval_text(&mut ev, &rd("rd_file_sub")).unwrap(), "-1");

    // A symlink loop is a host file system error and traps uncatchably instead
    // of returning a guest-observable error code.
    #[cfg(unix)]
    {
        let loop_dir = tmp.path().join("loop");
        fs::create_dir_all(&loop_dir).unwrap();
        symlink("x", loop_dir.join("x")).unwrap();
        let code = write_wasm(tmp.path(), "loop_read.wasm", READ_CODE_WAT);
        let expr = format!(
            r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "code"; }} {})"#,
            nix_path(&code),
            nix_path(&loop_dir)
        );
        assert_eq!(eval_err(&mut ev, &expr).kind, ErrorKind::Eval);
    }

    // Dropping a Session (which triggers fault-handler install on arena release)
    // must keep Wasmtime's signal-based OOB trap handler working in a new Session.
    drop(ev);
    let mut ev2 = fresh_ev(None, false);
    let oob_expr = format!(
        r#"builtins.tryEval (builtins.wasm {{ path = {}; function = "oob_load"; }} null)"#,
        nix_path(&traps)
    );
    assert_eq!(eval_err(&mut ev2, &oob_expr).kind, ErrorKind::Eval);
}

/// Missing subpaths beneath an existing store object are memoized, while a
/// missing top-level store path (or a subpath beneath it) stays unmemoized.
#[rstest]
fn memoizes_missing_subpath_under_existing_store_object_only(bin: Iets) {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let store = tmp.path().join("store");
    let existing_dir = store.join("00000000000000000000000000000000-pkg");
    let existing_file = existing_dir.join("data.bin");
    let absent = store.join("11111111111111111111111111111111-absent");
    fs::create_dir_all(&existing_dir).unwrap();
    fs::write(&existing_file, b"ok").unwrap();

    let probe = write_wasm(
        tmp.path(),
        "probe.wasm",
        r#"(module
          (import "nix_eval_v1" "fs_stat" (func $stat (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "fs_read" (func $read (param i32 i32 i32 i32 i32) (result i64)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "x")
          (data (i32.const 8) "a/b")
          (func $ret (param $r i32)
            (i32.store8 (i32.const 32) (select (local.get $r)
              (i32.sub (i32.const 0x1f) (local.get $r))
              (i32.ge_s (local.get $r) (i32.const 0))))
            (call $out (i32.const 32) (i32.const 1)))
          (func (export "stat_root") (param i32)
            (call $ret (call $stat (i32.const 1) (i32.const 0) (i32.const 0))))
          (func (export "stat_x") (param i32)
            (call $ret (call $stat (i32.const 1) (i32.const 0) (i32.const 1))))
          (func (export "stat_nested") (param i32)
            (call $ret (call $stat (i32.const 1) (i32.const 8) (i32.const 3))))
          (func (export "read_x") (param i32)
            (call $ret (i32.wrap_i64
              (call $read (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 64) (i32.const 16))))))"#,
    );

    let run = |func: &str, root: &Path, want_out: &str| -> String {
        let expr = format!(
            r#"builtins.wasm {{ path = {}; function = "{func}"; }} {}"#,
            nix_path(&probe),
            nix_path(root),
        );
        let out = ok(bin
            .cmd()
            .args([
                "eval",
                "--impure",
                "--no-tracing-cache",
                "--cache-dir",
                cache.to_str().unwrap(),
                "-E",
                &expr,
            ])
            .env("NIX_STORE_DIR", &store)
            .env("IETS_STATS", "1"));
        assert_eq!(stdout(&out).trim(), want_out, "{func} on {root:?}");
        stderr(&out)
    };

    for (func, root, want_out) in [
        ("stat_x", existing_dir.as_path(), "0"),
        ("stat_nested", existing_dir.as_path(), "0"),
        ("read_x", existing_dir.as_path(), "-1"),
        ("stat_x", existing_file.as_path(), "0"),
    ] {
        let first = run(func, root, want_out);
        assert!(
            first.contains("hits=0 (disk=0) misses=1"),
            "{func}: {first}"
        );
        let second = run(func, root, want_out);
        assert!(
            second.contains("hits=1 (disk=1) misses=0"),
            "{func}: {second}"
        );
    }

    for (func, want_out) in [("stat_root", "0"), ("stat_x", "0"), ("read_x", "-1")] {
        let first = run(func, &absent, want_out);
        assert!(
            first.contains("hits=0 (disk=0) misses=1"),
            "{func}: {first}"
        );
        let second = run(func, &absent, want_out);
        assert!(
            second.contains("hits=0 (disk=0) misses=1"),
            "{func}: {second}"
        );
    }
}
