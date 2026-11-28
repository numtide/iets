//! Integration tests for deterministic `builtins.wasm` and the `ValueId` handle ABI.
#![cfg(not(target_os = "wasi"))]

use std::fs;
use std::path::Path;
use std::str::from_utf8;
use std::sync::Arc;

use iets::api::value::Eval;
use iets::env::Env;
use iets::eval::{Error, ErrorKind, EvalConfig, Evaluator, Pos};
use iets::parallel;
use iets::print::print_ambiguous;
use iets::session::Session;
use iets::syntax::symbol::FxHashSet;
use iets::sys::{path_to_internal, temp_dir};
use iets::trace::Obs;
use tempfile::TempDir;

fn format_word(ev: &mut Evaluator, w: iets::runtime::Word) -> String {
    let mut out = Vec::new();
    let mut seen = FxHashSet::default();
    print_ambiguous(ev, w, 1, &mut out, &mut seen, 0).expect("print succeeds");
    String::from_utf8(out).expect("utf-8")
}

/// A session of its own whose caches live in `dir`, with the settings of an
/// isolated environment: no test writes the user's `~/.cache/iets`, and an
/// `IETS_CACHE=0` the process has turns no test's cache off.
fn private_session(dir: &Path) -> Arc<Session> {
    let session = Session::with_env(Env::isolated());
    // the settings read the environment of the session entered when they load
    let entered = session.enter();
    let _ = session.settings();
    drop(entered);
    session.set_cache_dir(dir.to_str().expect("utf-8 path"));
    session
}

/// A configuration on a [`private_session`].
fn private_config(dir: &TempDir) -> EvalConfig {
    EvalConfig::new().session(private_session(dir.path()))
}

fn eval_expr(expr: &str) -> String {
    let cache = tempfile::tempdir().expect("cache dir");
    let mut ev = private_config(&cache).build();
    let w = ev.eval_string(expr, b"/").expect("eval succeeds");
    let w = ev.force_deep(w).expect("force_deep succeeds");
    format_word(&mut ev, w)
}

fn eval_err(expr: &str) -> Error {
    let cache = tempfile::tempdir().expect("cache dir");
    let mut ev = private_config(&cache).build();
    let err = match ev.eval_string(expr, b"/") {
        Ok(w) => ev.force_deep(w).expect_err("expected eval error"),
        Err(e) => e,
    };
    *err
}

fn nix_str(s: &str) -> String {
    serde_json::to_string(s).expect("json escape")
}

/// The evaluator's form of `p`: `/C:/...` on Windows, which keeps
/// backslashes out of an expression.
fn internal(p: &Path) -> String {
    String::from_utf8(path_to_internal(p)).expect("utf-8 path")
}

/// `p` as a Nix path expression: a path literal cannot hold the colon of a
/// drive.
fn nix_path(p: &Path) -> String {
    format!("(/. + {})", nix_str(&internal(p)))
}

/// A temporary directory by its resolved name, which a pure evaluation's
/// project root has to match: Windows hands out the short `RUNNER~1` form.
fn resolved_tempdir() -> TempDir {
    tempfile::tempdir_in(temp_dir()).expect("tempdir")
}

#[test]
fn types_and_scalar_roundtrip() {
    let wat = r#"
(module
  (import "env" "get_type" (func $get_type (param i32) (result i32)))
  (import "env" "get_int" (func $get_int (param i32) (result i64)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (import "env" "get_float" (func $get_float (param i32) (result f64)))
  (import "env" "make_float" (func $make_float (param f64) (result i32)))
  (import "env" "get_bool" (func $get_bool (param i32) (result i32)))
  (import "env" "make_bool" (func $make_bool (param i32) (result i32)))
  (import "env" "make_null" (func $make_null (result i32)))
  (import "env" "copy_string" (func $copy_string (param i32 i32 i32) (result i32)))
  (import "env" "make_string" (func $make_string (param i32 i32) (result i32)))
  (import "env" "copy_list" (func $copy_list (param i32 i32 i32) (result i32)))
  (import "env" "make_list" (func $make_list (param i32 i32) (result i32)))
  (memory (export "memory") 1)

  (func (export "type_code") (param $v i32) (result i32)
    (call $make_int (i64.extend_i32_u (call $get_type (local.get $v))))
  )

  (func (export "inc_int") (param $v i32) (result i32)
    (call $make_int (i64.add (call $get_int (local.get $v)) (i64.const 1)))
  )

  (func (export "double_float") (param $v i32) (result i32)
    (call $make_float (f64.mul (call $get_float (local.get $v)) (f64.const 2.0)))
  )

  (func (export "neg_bool") (param $v i32) (result i32)
    (call $make_bool (i32.eqz (call $get_bool (local.get $v))))
  )

  (func (export "ret_null") (param $v i32) (result i32)
    (call $make_null)
  )

  ;; Prefix the input string with "hi:" using copy_string and make_string.
  (data (i32.const 0) "hi:")
  (func (export "greet") (param $v i32) (result i32)
    (local $len i32)
    (local.set $len (call $copy_string (local.get $v) (i32.const 3) (i32.const 1024)))
    (call $make_string (i32.const 0) (i32.add (local.get $len) (i32.const 3)))
  )

  ;; Reverse a two-element list without forcing its elements.
  (func (export "swap2") (param $v i32) (result i32)
    (local $a i32)
    (local $b i32)
    (drop (call $copy_list (local.get $v) (i32.const 64) (i32.const 4)))
    (local.set $a (i32.load (i32.const 64)))
    (local.set $b (i32.load (i32.const 68)))
    (i32.store (i32.const 64) (local.get $b))
    (i32.store (i32.const 68) (local.get $a))
    (call $make_list (i32.const 64) (i32.const 2))
  )
)
"#;

    let wat_lit = nix_str(wat);
    let expr = format!(
        r#"
let
  w = function: arg: builtins.wasm {{ wat = {wat_lit}; inherit function; }} arg;
in {{
  types = [
    (w "type_code" 1)
    (w "type_code" 1.5)
    (w "type_code" true)
    (w "type_code" "abc")
    (w "type_code" /tmp)
    (w "type_code" null)
    (w "type_code" {{ a = 1; }})
    (w "type_code" [ 1 2 ])
    (w "type_code" (x: x))
  ];
  inc = w "inc_int" 41;
  flt = w "double_float" 2.25;
  flt_from_int = w "double_float" 3;
  neg = w "neg_bool" true;
  nul = w "ret_null" 123;
  str = w "greet" "wasm";
  swapped = builtins.head (w "swap2" [ (throw "must not force") 99 ]);
}}
"#
    );

    let out = eval_expr(&expr);
    assert_eq!(
        out,
        r#"{ flt = 4.5; flt_from_int = 6; inc = 42; neg = false; nul = null; str = "hi:wasm"; swapped = 99; types = [ 1 2 3 4 5 6 7 8 9 ]; }"#
    );
}

#[test]
fn lazy_attrset_navigation_never_forces_throwing_siblings() {
    let wat = r#"
(module
  (import "env" "get_attr" (func $get_attr (param i32 i32 i32) (result i32)))
  (import "env" "get_int" (func $get_int (param i32) (result i64)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (import "env" "get_attrset" (func $get_attrset (param i32 i32 i32) (result i64)))
  (import "env" "copy_attrset" (func $copy_attrset (param i32 i32 i32) (result i32)))
  (import "env" "copy_attrname" (func $copy_attrname (param i32 i32 i32 i32)))
  (import "env" "make_attrset" (func $make_attrset (param i32 i32) (result i32)))
  (import "env" "make_string" (func $make_string (param i32 i32) (result i32)))
  (memory (export "memory") 1)

  (global $bump (mut i32) (i32.const 4096))
  (func (export "nix_wasm_alloc") (param $size i32) (param $align i32) (result i32)
    (local $ptr i32)
    (local $mask i32)
    (local.set $mask (i32.sub (local.get $align) (i32.const 1)))
    (local.set $ptr
      (i32.and
        (i32.add (global.get $bump) (local.get $mask))
        (i32.xor (local.get $mask) (i32.const -1))))
    (global.set $bump (i32.add (local.get $ptr) (local.get $size)))
    (local.get $ptr)
  )

  (data (i32.const 0) "good")
  (data (i32.const 16) "missing")
  (data (i32.const 32) "picked")
  (data (i32.const 48) "lazy")
  (data (i32.const 64) "bad")

  ;; Read "good", verify that "missing" returns 0, and return a new attribute
  ;; set that keeps the unforced "bad" thunk.
  (func (export "pick_good") (param $set i32) (result i32)
    (local $good i32)
    (local $miss i32)
    (local $bad i32)
    (local.set $good (call $get_attr (local.get $set) (i32.const 0) (i32.const 4)))
    (local.set $miss (call $get_attr (local.get $set) (i32.const 16) (i32.const 7)))
    (if (i32.ne (local.get $miss) (i32.const 0)) (then (unreachable)))
    (local.set $bad (call $get_attr (local.get $set) (i32.const 64) (i32.const 3)))
    (i32.store (i32.const 256) (i32.const 32))
    (i32.store (i32.const 260) (i32.const 6))
    (i32.store (i32.const 264)
      (call $make_int (i64.add (call $get_int (local.get $good)) (i64.const 1))))
    (i32.store (i32.const 268) (i32.const 48))
    (i32.store (i32.const 272) (i32.const 4))
    (i32.store (i32.const 276) (local.get $bad))
    (call $make_attrset (i32.const 256) (i32.const 2))
  )

  ;; Pass len = 4 to get_attrset to trigger a nix_wasm_alloc fallback. Return
  ;; the first attribute name in byte order without forcing any value.
  (func (export "first_sorted_key") (param $set i32) (result i32)
    (local $packed i64)
    (local $ptr i32)
    (local $count i32)
    (local $name_ptr i32)
    (local $name_len i32)
    (local.set $packed (call $get_attrset (local.get $set) (i32.const 128) (i32.const 4)))
    (local.set $ptr (i32.wrap_i64 (local.get $packed)))
    (local.set $count (i32.load (local.get $ptr)))
    (local.set $name_ptr
      (i32.add (local.get $ptr) (i32.mul (i32.add (local.get $count) (i32.const 1)) (i32.const 4))))
    (local.set $name_len (i32.const 0))
    (block $done
      (loop $scan
        (br_if $done (i32.eqz (i32.load8_u (i32.add (local.get $name_ptr) (local.get $name_len)))))
        (local.set $name_len (i32.add (local.get $name_len) (i32.const 1)))
        (br $scan)
      )
    )
    (call $make_string (local.get $name_ptr) (local.get $name_len))
  )

  ;; Test deprecated copy_attrset and copy_attrname on a union attribute set.
  (func (export "copy_first_name") (param $set i32) (result i32)
    (local $n i32)
    (local $name_len i32)
    (local.set $n (call $copy_attrset (local.get $set) (i32.const 512) (i32.const 16)))
    (if (i32.lt_u (local.get $n) (i32.const 1)) (then (unreachable)))
    (local.set $name_len (i32.load (i32.const 516)))
    (call $copy_attrname (local.get $set) (i32.const 0) (i32.const 768) (local.get $name_len))
    (call $make_string (i32.const 768) (local.get $name_len))
  )
)
"#;

    let wat_lit = nix_str(wat);
    let expr = format!(
        r#"
let
  w = function: arg: builtins.wasm {{ wat = {wat_lit}; inherit function; }} arg;
  res = w "pick_good" {{ good = 41; bad = throw "sibling forced"; }};
  first = w "first_sorted_key" {{ zebra = throw "z"; alpha = throw "a"; middle = throw "m"; }};
  unionName = w "copy_first_name" ({{ b = throw "b"; }} // {{ a = throw "a"; }});
in {{
  picked = res.picked;
  lazyThrew = !(builtins.tryEval res.lazy).success;
  inherit first;
  unionNameNonEmpty = builtins.stringLength unionName > 0;
}}
"#
    );

    assert_eq!(
        eval_expr(&expr),
        r#"{ first = "alpha"; lazyThrew = true; picked = 42; unionNameNonEmpty = true; }"#
    );
}

#[test]
#[cfg_attr(windows, ignore = "the store paths are Unix paths")]
fn string_context_is_preserved_across_wasm() {
    let wat = r#"
(module
  (import "env" "make_list" (func $make_list (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "wrap") (param $s i32) (result i32)
    (i32.store (i32.const 0) (local.get $s))
    (call $make_list (i32.const 0) (i32.const 1))
  )
)
"#;
    let wat_lit = nix_str(wat);
    let expr = format!(
        r#"
let
  sp = "/nix/store/z4wkdlk69gck09s64a8ghpn6h7bxhkyy-source";
  withCtx = builtins.appendContext "hello" {{ ${{sp}} = {{ path = true; }}; }};
  out = builtins.head (builtins.wasm {{ wat = {wat_lit}; function = "wrap"; }} withCtx);
in {{
  text = builtins.unsafeDiscardStringContext out;
  ctx = builtins.getContext out;
}}
"#
    );

    assert_eq!(
        eval_expr(&expr),
        r#"{ ctx = { "/nix/store/z4wkdlk69gck09s64a8ghpn6h7bxhkyy-source" = { path = true; }; }; text = "hello"; }"#
    );
}

#[test]
fn call_function_make_app_and_try_eval_catch_throw() {
    let wat = r#"
(module
  (import "env" "call_function" (func $call_function (param i32 i32 i32) (result i32)))
  (import "env" "make_app" (func $make_app (param i32 i32 i32) (result i32)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (import "env" "get_attr" (func $get_attr (param i32 i32 i32) (result i32)))
  (import "env" "make_list" (func $make_list (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "fn")
  (data (i32.const 16) "a")
  (data (i32.const 32) "b")

  (func (export "call2") (param $cfg i32) (result i32)
    (local $f i32)
    (local.set $f (call $get_attr (local.get $cfg) (i32.const 0) (i32.const 2)))
    (i32.store (i32.const 64) (call $get_attr (local.get $cfg) (i32.const 16) (i32.const 1)))
    (i32.store (i32.const 68) (call $get_attr (local.get $cfg) (i32.const 32) (i32.const 1)))
    (call $call_function (local.get $f) (i32.const 64) (i32.const 2))
  )

  (func (export "call1") (param $f i32) (result i32)
    (i32.store (i32.const 64) (call $make_int (i64.const 7)))
    (call $call_function (local.get $f) (i32.const 64) (i32.const 1))
  )

  ;; Place a lazy application in a list so returning the list does not force it.
  (func (export "lazy_app") (param $f i32) (result i32)
    (local $app i32)
    (i32.store (i32.const 64) (call $make_int (i64.const 1)))
    (local.set $app (call $make_app (local.get $f) (i32.const 64) (i32.const 1)))
    (i32.store (i32.const 80) (local.get $app))
    (i32.store (i32.const 84) (call $make_int (i64.const 123)))
    (call $make_list (i32.const 80) (i32.const 2))
  )
)
"#;

    let wat_lit = nix_str(wat);
    let expr = format!(
        r#"
let
  w = function: arg: builtins.wasm {{ wat = {wat_lit}; inherit function; }} arg;
  functor = {{ __functor = self: x: x * 3; }};
  lazyRes = w "lazy_app" (_: throw "deferred");
in {{
  curried = w "call2" {{ fn = a: b: a + b; a = 19; b = 23; }};
  functorRes = w "call1" functor;
  caught = (builtins.tryEval (w "call1" (_: throw "boom"))).success;
  lazySecond = builtins.elemAt lazyRes 1;
  lazyFirstThrows = !(builtins.tryEval (builtins.elemAt lazyRes 0)).success;
}}
"#
    );

    assert_eq!(
        eval_expr(&expr),
        "{ caught = false; curried = 42; functorRes = 21; lazyFirstThrows = true; lazySecond = 123; }"
    );
}

#[test]
fn read_file_v1_v2_make_path_and_trace_tracking() {
    let dir = resolved_tempdir();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).expect("mkdir");
    let binary = b"\x00\x01hello\x00world\xff";
    let bin_file = sub.join("blob.bin");
    fs::write(&bin_file, binary).expect("write bin");

    let wat = r#"
(module
  (import "env" "make_path" (func $make_path (param i32 i32 i32) (result i32)))
  (import "env" "copy_path" (func $copy_path (param i32 i32 i32) (result i32)))
  (import "env" "read_file" (func $read_file (param i32 i32 i32) (result i32)))
  (import "env" "read_file_v2" (func $read_file_v2 (param i32) (result i64)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (import "env" "make_list" (func $make_list (param i32 i32) (result i32)))
  (memory (export "memory") 1)

  (global $bump (mut i32) (i32.const 4096))
  (func (export "nix_wasm_alloc") (param $size i32) (param $align i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $size)))
    (local.get $ptr)
  )

  (global $inited (mut i32) (i32.const 0))
  (func (export "nix_wasm_init_v1")
    (global.set $inited (i32.const 1))
  )

  (data (i32.const 0) "sub/blob.bin")

  (func (export "main") (param $base i32) (result i32)
    (local $p i32)
    (local $plen i32)
    (local $v1_len i32)
    (local $packed i64)
    (local $v2_ptr i32)
    (local $v2_len i32)
    (local.set $p (call $make_path (local.get $base) (i32.const 0) (i32.const 12)))
    (local.set $plen (call $copy_path (local.get $p) (i32.const 128) (i32.const 512)))
    (local.set $v1_len (call $read_file (local.get $p) (i32.const 1024) (i32.const 64)))
    (local.set $packed (call $read_file_v2 (local.get $p)))
    (local.set $v2_ptr (i32.wrap_i64 (local.get $packed)))
    (local.set $v2_len (i32.wrap_i64 (i64.shr_u (local.get $packed) (i64.const 32))))
    (i32.store (i32.const 2048) (call $make_int (i64.extend_i32_u (global.get $inited))))
    (i32.store (i32.const 2052) (call $make_int (i64.extend_i32_u (local.get $v1_len))))
    (i32.store (i32.const 2056) (call $make_int (i64.extend_i32_u (local.get $v2_len))))
    (i32.store (i32.const 2060) (call $make_int (i64.extend_i32_u (i32.load8_u (local.get $v2_ptr)))))
    (i32.store (i32.const 2064)
      (call $make_int (i64.extend_i32_u
        (i32.load8_u (i32.add (local.get $v2_ptr) (i32.sub (local.get $v2_len) (i32.const 1)))))))
    (i32.store (i32.const 2068) (call $make_int (i64.extend_i32_u (local.get $plen))))
    (call $make_list (i32.const 2048) (i32.const 6))
  )
)
"#;

    let mod_path = dir.path().join("reader.wat");
    fs::write(&mod_path, wat).expect("write wat");

    let cache = tempfile::tempdir().expect("cache dir");
    let mut ev = private_config(&cache)
        .pure(true)
        .project_root(Some(path_to_internal(dir.path())))
        .trace(true)
        .build();

    let expr = format!(
        "builtins.wasm {} {}",
        nix_path(&mod_path),
        nix_path(dir.path())
    );
    let w = ev
        .eval_string(&expr, &path_to_internal(dir.path()))
        .expect("eval succeeds");
    let w = ev.force_deep(w).expect("force_deep");
    let printed = format_word(&mut ev, w);
    let expected_plen = internal(&bin_file).len();
    assert_eq!(
        printed,
        format!(
            "[ 1 {} {} 0 255 {} ]",
            binary.len(),
            binary.len(),
            expected_plen
        )
    );

    let obs = ev.trace().take();
    let observed_files: Vec<&str> = obs
        .iter()
        .filter_map(|o| match o {
            Obs::File { path, .. } => from_utf8(path).ok(),
            _ => None,
        })
        .collect();
    assert!(
        observed_files.contains(&internal(&mod_path).as_str()),
        "module read must be recorded in trace: {observed_files:?}"
    );
    assert!(
        observed_files.contains(&internal(&bin_file).as_str()),
        "guest read_file must be recorded in trace: {observed_files:?}"
    );

    // Pure evaluation rejects reads outside the project root.
    let outside = tempfile::NamedTempFile::new().expect("outside file");
    fs::write(outside.path(), b"secret").expect("write outside");
    let wat_read_direct = r#"
(module
  (import "env" "read_file" (func $read_file (param i32 i32 i32) (result i32)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)
  (func (export "read") (param $p i32) (result i32)
    (call $make_int (i64.extend_i32_u (call $read_file (local.get $p) (i32.const 0) (i32.const 64))))
  )
)
"#;
    let mut pure_ev = private_config(&cache)
        .pure(true)
        .project_root(Some(path_to_internal(dir.path())))
        .build();
    let escape_expr = format!(
        "builtins.wasm {{ wat = {}; function = \"read\"; }} {}",
        nix_str(wat_read_direct),
        nix_path(outside.path())
    );
    let err = pure_ev
        .eval_string(&escape_expr, &path_to_internal(dir.path()))
        .expect_err("pure eval must reject reads outside project root");
    assert!(
        err.msg.contains("forbidden in pure evaluation"),
        "unexpected error: {}",
        err.msg
    );
}

#[test]
fn panic_warn_and_wasi_rejection() {
    let panic_wat = r#"
(module
  (import "env" "panic" (func $panic (param i32 i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "guest exploded")
  (func (export "boom") (param i32) (result i32)
    (call $panic (i32.const 0) (i32.const 14))
    (unreachable)
  )
)
"#;
    let err = eval_err(&format!(
        "builtins.wasm {{ wat = {}; function = \"boom\"; }} 0",
        nix_str(panic_wat)
    ));
    assert_eq!(err.kind, ErrorKind::Eval);
    assert!(
        err.msg.contains("Wasm panic: guest exploded"),
        "unexpected panic msg: {}",
        err.msg
    );

    let warn_wat = r#"
(module
  (import "env" "warn" (func $warn (param i32 i32)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "hello from wasm")
  (func (export "say") (param i32) (result i32)
    (call $warn (i32.const 0) (i32.const 15))
    (call $make_int (i64.const 7))
  )
)
"#;
    assert_eq!(
        eval_expr(&format!(
            "builtins.wasm {{ wat = {}; function = \"say\"; }} 0",
            nix_str(warn_wat)
        )),
        "7"
    );

    let wasi_wat = r#"
(module
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1)
  (func (export "main") (param i32) (result i32)
    (call $exit (i32.const 0))
    (i32.const 0)
  )
)
"#;
    let wasi_err = eval_err(&format!(
        "builtins.wasm {{ wat = {}; function = \"main\"; }} 0",
        nix_str(wasi_wat)
    ));
    assert!(
        wasi_err.msg.contains("WASI is disabled"),
        "unexpected WASI error: {}",
        wasi_err.msg
    );
}

#[test]
fn nan_canonicalization_produces_canonical_quiet_nan_bits() {
    let wat = r#"
(module
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)
  (func (export "nan_bits") (param i32) (result i32)
    (local $a f64)
    (local $b f64)
    (local.set $a (f64.reinterpret_i64 (i64.const 0x7ff8000000001234)))
    (local.set $b (f64.const 1.0))
    (call $make_int (i64.reinterpret_f64 (f64.add (local.get $a) (local.get $b))))
  )
)
"#;
    let cache = tempfile::tempdir().expect("cache dir");
    let mut ev = private_config(&cache).build();
    let mut api = Eval::new(&mut ev);
    let expr = format!(
        "builtins.wasm {{ wat = {}; function = \"nan_bits\"; }} 0",
        nix_str(wat)
    );
    let v = api.eval_expr(&expr, b"/").expect("eval");
    let bits = api.force(v).expect("force").as_int().expect("int") as u64;
    assert_eq!(bits, 0x7ff8_0000_0000_0000_u64, "NaN must be canonicalized");
}

#[test]
fn deterministic_memory_cap_traps_on_excessive_growth() {
    // 5000 pages is 320 MiB, which exceeds the fixed 256 MiB cap.
    let grow_wat = r#"
(module
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)
  (func (export "grow") (param i32) (result i32)
    (call $make_int (i64.extend_i32_s (memory.grow (i32.const 5000))))
  )
)
"#;
    let err = eval_err(&format!(
        "builtins.wasm {{ wat = {}; function = \"grow\"; }} 0",
        nix_str(grow_wat)
    ));
    assert_eq!(err.kind, ErrorKind::Eval);
    assert!(
        err.msg.contains("Wasm trap"),
        "expected deterministic trap on memory cap, got: {}",
        err.msg
    );
}

#[test]
fn parallel_evaluation_runs_wasm_soundly() {
    let wat = r#"
(module
  (import "env" "get_int" (func $get_int (param i32) (result i64)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)
  (func (export "sq") (param $v i32) (result i32)
    (local $x i64)
    (local.set $x (call $get_int (local.get $v)))
    (call $make_int (i64.mul (local.get $x) (local.get $x)))
  )
)
"#;
    let expr = format!(
        r#"
let
  sq = builtins.wasm {{ wat = {}; function = "sq"; }};
  xs = builtins.genList (i: sq (i + 1)) 32;
in builtins.foldl' (a: b: a + b) 0 xs
"#,
        nix_str(wat)
    );
    let cache = tempfile::tempdir().expect("cache dir");
    let ev = private_config(&cache).build();
    let sum = parallel::try_run(4, ev, move |ev| {
        let w = ev.eval_string(&expr, b"/").expect("eval");
        ev.force_int(w, Pos::NONE, "test").expect("int")
    })
    .expect("parallel run");
    // Sum of squares from 1 to 32 is 11440.
    assert_eq!(sum, 11_440);
}

#[test]
fn config_and_boundary_validation_errors() {
    let min_wat = nix_str(
        r#"(module (memory (export "memory") 1) (func (export "id") (param i32) (result i32) (local.get 0)))"#,
    );

    assert!(
        eval_err(&format!(
            "builtins.wasm {{ wat = {min_wat}; function = \"id\"; bogus = 1; }} 0"
        ))
        .msg
        .contains("unknown attribute 'bogus'")
    );
    assert!(
        eval_err(&format!(
            "builtins.wasm {{ wat = {min_wat}; path = /tmp/x.wasm; function = \"id\"; }} 0"
        ))
        .msg
        .contains("mutually exclusive")
    );
    assert!(
        eval_err("builtins.wasm { function = \"id\"; } 0")
            .msg
            .contains("missing required 'path' or 'wat'")
    );
    assert!(
        eval_err(&format!("builtins.wasm {{ wat = {min_wat}; }} 0"))
            .msg
            .contains("missing required 'function'")
    );

    // ValueId 0 and out-of-bounds memory accesses fail with an evaluation error.
    let bad_id_wat = nix_str(
        r#"(module
          (import "env" "get_int" (func $get_int (param i32) (result i64)))
          (memory (export "memory") 1)
          (func (export "f") (param i32) (result i32) (drop (call $get_int (i32.const 0))) (i32.const 1)))"#,
    );
    assert!(
        eval_err(&format!(
            "builtins.wasm {{ wat = {bad_id_wat}; function = \"f\"; }} 1"
        ))
        .msg
        .contains("invalid ValueId 0")
    );

    let oob_wat = nix_str(
        r#"(module
          (import "env" "make_string" (func $make_string (param i32 i32) (result i32)))
          (memory (export "memory") 1)
          (func (export "f") (param i32) (result i32) (call $make_string (i32.const 65500) (i32.const 100))))"#,
    );
    assert!(
        eval_err(&format!(
            "builtins.wasm {{ wat = {oob_wat}; function = \"f\"; }} 1"
        ))
        .msg
        .contains("out of bounds")
    );

    // Minimal binary .wasm module on disk that exports memory and an identity function.
    let wasm_bin: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01,
        0x7f, 0x03, 0x02, 0x01, 0x00, 0x05, 0x03, 0x01, 0x00, 0x01, 0x07, 0x0f, 0x02, 0x06, b'm',
        b'e', b'm', b'o', b'r', b'y', 0x02, 0x00, 0x02, b'i', b'd', 0x00, 0x00, 0x0a, 0x06, 0x01,
        0x04, 0x00, 0x20, 0x00, 0x0b,
    ];
    let dir = tempfile::tempdir().expect("tempdir");
    let wasm_path = dir.path().join("id.wasm");
    fs::write(&wasm_path, wasm_bin).expect("write wasm");
    assert_eq!(
        eval_expr(&format!(
            "builtins.wasm {{ path = {}; function = \"id\"; }} 1337",
            nix_path(&wasm_path)
        )),
        "1337"
    );
}

/// An unbounded guest loop stops at the fixed fuel budget with a clean error.
/// The body charges about 40,000 fuel per turn but compiles to nothing, so
/// the budget runs out in milliseconds.
#[test]
fn a_looping_guest_runs_out_of_fuel() {
    let body = "(local.set 1 (local.get 1))\n".repeat(20_000);
    let wat = format!(
        r#"(module
  (memory (export "memory") 1)
  (func (export "spin") (param i32) (result i32)
    (local i32)
    (loop $l {body} (br $l))
    (unreachable)))"#
    );
    let err = eval_err(&format!(
        r#"builtins.wasm {{ wat = {}; function = "spin"; }} null"#,
        nix_str(&wat)
    ));
    assert!(err.msg.contains("out of fuel"), "{}", err.msg);
}

/// A call holds a bounded number of values, and a guest-requested value is
/// charged against the host budget before the host allocates it.
#[test]
fn host_allocations_are_bounded_per_call() {
    let wat = r#"(module
  (import "env" "make_null" (func $null (result i32)))
  (import "env" "make_list" (func $list (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "handles") (param i32) (result i32)
    (loop $l (drop (call $null)) (br $l))
    (unreachable))
  (func (export "bytes") (param i32) (result i32)
    (call $list (i32.const 0) (i32.const 40000000))))"#;
    let call = |f: &str| {
        eval_err(&format!(
            r#"builtins.wasm {{ wat = {}; function = "{f}"; }} null"#,
            nix_str(wat)
        ))
    };
    let handles = call("handles");
    assert!(
        handles.msg.contains("values in one call"),
        "{}",
        handles.msg
    );
    let bytes = call("bytes");
    assert!(bytes.msg.contains("MiB of values"), "{}", bytes.msg);
}

/// Nested calls through `call_function` hold an instance each. More of them
/// than the pool has slots still run, outside the pool.
#[test]
fn nested_calls_beyond_the_pool_still_run() {
    let wat = r#"(module
  (import "env" "get_type" (func $type (param i32) (result i32)))
  (import "env" "call_function" (func $call (param i32 i32 i32) (result i32)))
  (import "env" "make_int" (func $int (param i64) (result i32)))
  (memory (export "memory") 1)
  (func (export "nest") (param $f i32) (result i32)
    (if (result i32) (i32.eq (call $type (local.get $f)) (i32.const 6))
      (then (call $int (i64.const 7)))
      (else
        (i32.store (i32.const 0) (local.get $f))
        (call $call (local.get $f) (i32.const 0) (i32.const 1))))))"#;
    let expr = format!(
        r#"let
          w = builtins.wasm {{ wat = {}; function = "nest"; }};
          go = n: w (if n == 0 then null else (_: go (n - 1)));
        in go 40"#,
        nix_str(wat)
    );
    assert_eq!(eval_expr(&expr), "7");
}

/// A module whose instance is too large for a pool slot runs without the
/// pool, as on a host that cannot reserve one, instead of failing to compile.
#[test]
fn a_module_too_large_for_a_pool_slot_still_runs() {
    let globals = "(global i64 (i64.const 0))\n".repeat(80_000);
    let wat = format!(
        r#"(module
  (memory (export "memory") 1)
  {globals}
  (func (export "id") (param $a i32) (result i32) (local.get $a)))"#
    );
    let expr = format!(
        r#"builtins.wasm {{ wat = {}; function = "id"; }} 7"#,
        nix_str(&wat)
    );
    assert_eq!(eval_expr(&expr), "7");
}

/// `copy_attrset` and `copy_attrname` list names in bytewise order, as
/// `get_attrset` does, whatever order the names were interned in.
#[test]
fn copied_attr_names_come_in_bytewise_order() {
    let wat = r#"(module
  (import "env" "copy_attrset" (func $copy (param i32 i32 i32) (result i32)))
  (import "env" "copy_attrname" (func $name (param i32 i32 i32 i32)))
  (import "env" "make_string" (func $str (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "first") (param $set i32) (result i32)
    (drop (call $copy (local.get $set) (i32.const 0) (i32.const 8)))
    (call $name (local.get $set) (i32.const 0) (i32.const 64) (i32.load (i32.const 4)))
    (call $str (i32.const 64) (i32.load (i32.const 4)))))"#;
    let expr = format!(
        r#"builtins.wasm {{ wat = {}; function = "first"; }} {{ zq_b = 1; zq_a = 2; }}"#,
        nix_str(wat)
    );
    assert_eq!(eval_expr(&expr), r#""zq_a""#);
}

/// A start function runs during instantiation and can already use the
/// exported memory.
#[test]
fn a_start_function_can_use_memory() {
    let wat = r#"(module
  (import "env" "make_string" (func $str (param i32 i32) (result i32)))
  (import "env" "make_int" (func $int (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "hi")
  (func $start (drop (call $str (i32.const 0) (i32.const 2))))
  (start $start)
  (func (export "go") (param i32) (result i32) (call $int (i64.const 1))))"#;
    let expr = format!(
        r#"builtins.wasm {{ wat = {}; function = "go"; }} null"#,
        nix_str(wat)
    );
    assert_eq!(eval_expr(&expr), "1");
}
