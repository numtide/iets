//! Integration tests for deterministic `builtins.wasm` and the `ValueId` handle ABI.
#![cfg(not(target_os = "wasi"))]

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::str::from_utf8;

use iets::api::value::Eval;
use iets::eval::{Error, ErrorKind, EvalConfig, Evaluator, Pos};
use iets::parallel;
use iets::print::print_ambiguous;
use iets::syntax::symbol::FxHashSet;
use iets::trace::Obs;

fn format_word(ev: &mut Evaluator, w: iets::runtime::Word) -> String {
    let mut out = Vec::new();
    let mut seen = FxHashSet::default();
    print_ambiguous(ev, w, 1, &mut out, &mut seen, 0).expect("print succeeds");
    String::from_utf8(out).expect("utf-8")
}

fn eval_expr(expr: &str) -> String {
    let mut ev = Evaluator::new();
    let w = ev.eval_string(expr, b"/").expect("eval succeeds");
    let w = ev.force_deep(w).expect("force_deep succeeds");
    format_word(&mut ev, w)
}

fn eval_err(expr: &str) -> Error {
    let mut ev = Evaluator::new();
    let err = match ev.eval_string(expr, b"/") {
        Ok(w) => ev.force_deep(w).expect_err("expected eval error"),
        Err(e) => e,
    };
    *err
}

fn nix_str(s: &str) -> String {
    serde_json::to_string(s).expect("json escape")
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
    let dir = tempfile::tempdir().expect("tempdir");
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

    let mut ev = EvalConfig::new()
        .pure(true)
        .project_root(Some(dir.path().as_os_str().as_encoded_bytes().to_vec()))
        .trace(true)
        .build();

    let expr = format!(
        "builtins.wasm {} {}",
        mod_path.display(),
        dir.path().display()
    );
    let w = ev
        .eval_string(&expr, dir.path().as_os_str().as_encoded_bytes())
        .expect("eval succeeds");
    let w = ev.force_deep(w).expect("force_deep");
    let printed = format_word(&mut ev, w);
    let expected_plen = bin_file.as_os_str().len();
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
    let observed_files: Vec<&Path> = obs
        .iter()
        .filter_map(|o| match o {
            Obs::File { path, .. } => from_utf8(path).ok().map(Path::new),
            _ => None,
        })
        .collect();
    assert!(
        observed_files.contains(&mod_path.as_path()),
        "module read must be recorded in trace: {observed_files:?}"
    );
    assert!(
        observed_files.contains(&bin_file.as_path()),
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
    let mut pure_ev = EvalConfig::new()
        .pure(true)
        .project_root(Some(dir.path().as_os_str().as_encoded_bytes().to_vec()))
        .build();
    let escape_expr = format!(
        "builtins.wasm {{ wat = {}; function = \"read\"; }} {}",
        nix_str(wat_read_direct),
        outside.path().display()
    );
    let err = pure_ev
        .eval_string(&escape_expr, dir.path().as_os_str().as_encoded_bytes())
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
    let mut ev = Evaluator::new();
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
    let ev = Evaluator::new();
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
            wasm_path.display()
        )),
        "1337"
    );
}

#[test]
fn read_dir_matches_builtins_readdir_and_tracks_trace() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("alpha.txt"), b"hi").expect("write");
    fs::create_dir(dir.path().join("nested")).expect("mkdir");
    #[cfg(unix)]
    symlink("alpha.txt", dir.path().join("link")).expect("symlink");

    let wat = r#"
(module
  (import "env" "read_dir" (func $read_dir (param i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "ls") (param $p i32) (result i32)
    (call $read_dir (local.get $p))
  )
)
"#;

    let mut ev = EvalConfig::new()
        .pure(true)
        .project_root(Some(dir.path().as_os_str().as_encoded_bytes().to_vec()))
        .trace(true)
        .build();
    let root = dir.path().as_os_str().as_encoded_bytes();
    let guest = format!(
        "builtins.wasm {{ wat = {}; function = \"ls\"; }} {}",
        nix_str(wat),
        dir.path().display()
    );
    let w = ev.eval_string(&guest, root).expect("eval");
    let w = ev.force_deep(w).expect("force");
    let listed = format_word(&mut ev, w);

    // the guest's reads alone, before the stock listing records its own
    let obs = ev.trace().take();
    let observed_dirs: Vec<&Path> = obs
        .iter()
        .filter_map(|o| match o {
            Obs::Dir { path, .. } => from_utf8(path).ok().map(Path::new),
            _ => None,
        })
        .collect();
    assert!(
        observed_dirs.contains(&dir.path()),
        "read_dir must record Obs::Dir in trace: {observed_dirs:?}"
    );

    let stock = ev
        .eval_string(&format!("builtins.readDir {}", dir.path().display()), root)
        .expect("eval");
    let stock = ev.force_deep(stock).expect("force");
    assert_eq!(listed, format_word(&mut ev, stock));

    // Pure evaluation rejects directory listings outside the project root.
    let outside = tempfile::tempdir().expect("outside dir");
    let mut pure_ev = EvalConfig::new()
        .pure(true)
        .project_root(Some(dir.path().as_os_str().as_encoded_bytes().to_vec()))
        .build();
    let esc = format!(
        "builtins.wasm {{ wat = {}; function = \"ls\"; }} {}",
        nix_str(wat),
        outside.path().display()
    );
    let err = pure_ev
        .eval_string(&esc, dir.path().as_os_str().as_encoded_bytes())
        .expect_err("pure eval must block outside read_dir");
    assert!(err.msg.contains("forbidden in pure evaluation"));
}

#[test]
fn hybrid_lazy_navigation_with_cbor_roundtrip_preserves_paths_and_context() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("note.txt"), b"hello-wasm").expect("write");

    // The guest reads `payload` without forcing the throwing `poison` sibling,
    // calls `read_dir` and `read_file_v2`, round-trips `payload` through
    // `to_cbor` with `len = 0` and `from_cbor`, and tests the caller-buffer
    // path of `to_cbor`.
    let wat = r#"
(module
  (import "env" "get_attr" (func $get_attr (param i32 i32 i32) (result i32)))
  (import "env" "make_path" (func $make_path (param i32 i32 i32) (result i32)))
  (import "env" "read_dir" (func $read_dir (param i32) (result i32)))
  (import "env" "read_file_v2" (func $read_file_v2 (param i32) (result i64)))
  (import "env" "to_cbor" (func $to_cbor (param i32 i32 i32) (result i64)))
  (import "env" "from_cbor" (func $from_cbor (param i32 i32) (result i32)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (import "env" "make_attrset" (func $make_attrset (param i32 i32) (result i32)))
  (memory (export "memory") 1)

  (global $bump (mut i32) (i32.const 4096))
  (func (export "nix_wasm_alloc") (param $size i32) (param $align i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $size)))
    (local.get $ptr)
  )

  (data (i32.const 0) "payload")
  (data (i32.const 16) "dir")
  (data (i32.const 32) "note.txt")
  (data (i32.const 48) "roundtrip")
  (data (i32.const 64) "entries")
  (data (i32.const 80) "fileLen")
  (data (i32.const 96) "fastLen")

  (func (export "hybrid") (param $arg i32) (result i32)
    (local $payload i32)
    (local $dir i32)
    (local $entries i32)
    (local $note i32)
    (local $file_packed i64)
    (local $cbor_packed i64)
    (local $fast_packed i64)
    (local $rebuilt i32)
    (local.set $payload (call $get_attr (local.get $arg) (i32.const 0) (i32.const 7)))
    (local.set $dir (call $get_attr (local.get $arg) (i32.const 16) (i32.const 3)))
    (local.set $entries (call $read_dir (local.get $dir)))
    (local.set $note (call $make_path (local.get $dir) (i32.const 32) (i32.const 8)))
    (local.set $file_packed (call $read_file_v2 (local.get $note)))
    ;; Allocation fallback path with len = 0.
    (local.set $cbor_packed (call $to_cbor (local.get $payload) (i32.const 0) (i32.const 0)))
    (local.set $rebuilt
      (call $from_cbor
        (i32.wrap_i64 (local.get $cbor_packed))
        (i32.wrap_i64 (i64.shr_u (local.get $cbor_packed) (i64.const 32)))))
    ;; Caller-buffer path using 2048 bytes of scratch memory at offset 1024.
    (local.set $fast_packed (call $to_cbor (local.get $entries) (i32.const 1024) (i32.const 2048)))
    (if (i32.ne (i32.wrap_i64 (local.get $fast_packed)) (i32.const 1024)) (then (unreachable)))
    ;; Return { roundtrip, entries, fileLen, fastLen }.
    (i32.store (i32.const 256) (i32.const 48))
    (i32.store (i32.const 260) (i32.const 9))
    (i32.store (i32.const 264) (local.get $rebuilt))
    (i32.store (i32.const 268) (i32.const 64))
    (i32.store (i32.const 272) (i32.const 7))
    (i32.store (i32.const 276) (local.get $entries))
    (i32.store (i32.const 280) (i32.const 80))
    (i32.store (i32.const 284) (i32.const 7))
    (i32.store (i32.const 288)
      (call $make_int (i64.shr_u (local.get $file_packed) (i64.const 32))))
    (i32.store (i32.const 292) (i32.const 96))
    (i32.store (i32.const 296) (i32.const 7))
    (i32.store (i32.const 300)
      (call $make_int (i64.shr_u (local.get $fast_packed) (i64.const 32))))
    (call $make_attrset (i32.const 256) (i32.const 4))
  )
)
"#;

    let expr = format!(
        r#"
let
  src = "/nix/store/z4wkdlk69gck09s64a8ghpn6h7bxhkyy-source";
  drv = "/nix/store/00000000000000000000000000000000-pkg.drv";
  ctxStr = builtins.appendContext "built" {{
    ${{src}} = {{ path = true; }};
    ${{drv}} = {{ allOutputs = true; outputs = [ "out" ]; }};
  }};
  res = builtins.wasm {{ wat = {wat}; function = "hybrid"; }} {{
    poison = throw "must not force sibling";
    dir = {dir};
    payload = {{
      n = -42;
      f = 3.5;
      p = /tmp/sample;
      s = ctxStr;
      xs = [ true false null "ok" ];
    }};
  }};
in {{
  fileLen = res.fileLen;
  fastOk = res.fastLen > 0;
  entries = res.entries;
  n = res.roundtrip.n;
  f = res.roundtrip.f;
  p = res.roundtrip.p;
  xs = res.roundtrip.xs;
  text = builtins.unsafeDiscardStringContext res.roundtrip.s;
  ctx = builtins.getContext res.roundtrip.s;
}}
"#,
        wat = nix_str(wat),
        dir = dir.path().display()
    );

    assert_eq!(
        eval_expr(&expr),
        r#"{ ctx = { "/nix/store/00000000000000000000000000000000-pkg.drv" = { allOutputs = true; outputs = [ "out" ]; }; "/nix/store/z4wkdlk69gck09s64a8ghpn6h7bxhkyy-source" = { path = true; }; }; entries = { "note.txt" = "regular"; }; f = 3.5; fastOk = true; fileLen = 10; n = -42; p = /tmp/sample; text = "built"; xs = [ true false null "ok" ]; }"#
    );
}

#[test]
fn pure_call_memoization_hits_and_invalidates_on_file_and_dir_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_file = dir.path().join("val.txt");
    fs::write(&data_file, b"v1").expect("write v1");

    let wat = r#"
(module
  (import "env" "read_file_v2" (func $read_file_v2 (param i32) (result i64)))
  (import "env" "read_dir" (func $read_dir (param i32) (result i32)))
  (import "env" "make_string" (func $make_string (param i32 i32) (result i32)))
  (import "env" "call_function" (func $call_function (param i32 i32 i32) (result i32)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)

  (global $bump (mut i32) (i32.const 4096))
  (func (export "nix_wasm_alloc") (param $size i32) (param $align i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $size)))
    (local.get $ptr)
  )

  (func (export "read_txt") (param $p i32) (result i32)
    (local $packed i64)
    (local.set $packed (call $read_file_v2 (local.get $p)))
    (call $make_string
      (i32.wrap_i64 (local.get $packed))
      (i32.wrap_i64 (i64.shr_u (local.get $packed) (i64.const 32))))
  )

  (func (export "ls") (param $p i32) (result i32)
    (call $read_dir (local.get $p))
  )

  (func (export "call_cb") (param $f i32) (result i32)
    (i32.store (i32.const 0) (call $make_int (i64.const 10)))
    (call $call_function (local.get $f) (i32.const 0) (i32.const 1))
  )
)
"#;

    let mut ev = EvalConfig::new().trace(true).build();
    let wat_lit = nix_str(wat);
    let read_expr = format!(
        "builtins.wasm {{ wat = {wat_lit}; function = \"read_txt\"; }} {}",
        data_file.display()
    );

    // First call misses the memo table.
    let w1 = ev.eval_string(&read_expr, b"/").expect("call 1");
    assert_eq!(format_word(&mut ev, w1), "\"v1\"");
    assert_eq!(ev.wasm_stats().cache_misses, 1);
    assert_eq!(ev.wasm_stats().cache_hits, 0);

    // Second call with an unchanged file hits the memo table and records Obs::File.
    let _ = ev.trace().take();
    let w2 = ev.eval_string(&read_expr, b"/").expect("call 2");
    assert_eq!(format_word(&mut ev, w2), "\"v1\"");
    assert_eq!(ev.wasm_stats().cache_hits, 1);
    assert_eq!(ev.wasm_stats().cache_misses, 1);
    let hit_obs = ev.trace().take();
    assert!(
        hit_obs.iter().any(|o| matches!(o, Obs::File { path, .. } if path == data_file.as_os_str().as_encoded_bytes())),
        "memo hit must still record Obs::File in trace"
    );

    // Modifying the file on disk invalidates the memo entry on the next call.
    fs::write(&data_file, b"v2-updated").expect("write v2");
    let w3 = ev.eval_string(&read_expr, b"/").expect("call 3");
    assert_eq!(format_word(&mut ev, w3), "\"v2-updated\"");
    assert_eq!(ev.wasm_stats().cache_hits, 1);
    assert_eq!(ev.wasm_stats().cache_misses, 2);

    // Directory listings hit the memo table when unchanged and invalidate when a new file appears.
    let dir_expr = format!(
        "builtins.wasm {{ wat = {wat_lit}; function = \"ls\"; }} {}",
        dir.path().display()
    );
    let d1 = ev.eval_string(&dir_expr, b"/").expect("dir 1");
    let d1 = ev.force_deep(d1).expect("force");
    assert_eq!(format_word(&mut ev, d1), r#"{ "val.txt" = "regular"; }"#);
    assert_eq!(ev.wasm_stats().cache_misses, 3);

    let d2 = ev.eval_string(&dir_expr, b"/").expect("dir 2");
    let d2 = ev.force_deep(d2).expect("force");
    assert_eq!(format_word(&mut ev, d2), r#"{ "val.txt" = "regular"; }"#);
    assert_eq!(ev.wasm_stats().cache_hits, 2);

    fs::write(dir.path().join("extra.txt"), b"x").expect("write extra");
    let d3 = ev.eval_string(&dir_expr, b"/").expect("dir 3");
    let d3 = ev.force_deep(d3).expect("force");
    assert_eq!(
        format_word(&mut ev, d3),
        r#"{ "extra.txt" = "regular"; "val.txt" = "regular"; }"#
    );
    assert_eq!(ev.wasm_stats().cache_misses, 4);

    // Calls that accept functions or invoke call_function do not enter the memo table.
    let cb_expr =
        format!("builtins.wasm {{ wat = {wat_lit}; function = \"call_cb\"; }} (x: x + 5)");
    let c1 = ev.eval_string(&cb_expr, b"/").expect("cb 1");
    let c2 = ev.eval_string(&cb_expr, b"/").expect("cb 2");
    assert_eq!(format_word(&mut ev, c1), "15");
    assert_eq!(format_word(&mut ev, c2), "15");
    assert_eq!(ev.wasm_stats().cache_hits, 2);
    assert_eq!(ev.wasm_stats().cache_misses, 6);
}

#[test]
fn persistent_disk_memo_hits_across_evaluators_and_invalidates_on_change() {
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let data_dir = tempfile::tempdir().expect("data dir");
    let data_file = data_dir.path().join("val.txt");
    fs::write(&data_file, b"from-disk-v1").expect("write v1");

    let wat = r#"
(module
  (import "env" "read_file_v2" (func $read_file_v2 (param i32) (result i64)))
  (import "env" "make_string" (func $make_string (param i32 i32) (result i32)))
  (memory (export "memory") 1)

  (global $bump (mut i32) (i32.const 4096))
  (func (export "nix_wasm_alloc") (param $size i32) (param $align i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $size)))
    (local.get $ptr)
  )

  (func (export "read_txt") (param $p i32) (result i32)
    (local $packed i64)
    (local.set $packed (call $read_file_v2 (local.get $p)))
    (call $make_string
      (i32.wrap_i64 (local.get $packed))
      (i32.wrap_i64 (i64.shr_u (local.get $packed) (i64.const 32))))
  )
)
"#;
    let expr = format!(
        r#"builtins.wasm {{ wat = {}; function = "read_txt"; }} {}"#,
        nix_str(wat),
        data_file.display()
    );

    let run_in_fresh_session = |expr: &str| {
        let session = iets::session::Session::new();
        session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
        let _entered = session.enter();
        let mut ev = EvalConfig::new().trace(true).build();
        let w = ev.eval_string(expr, b"/").expect("eval");
        let text = format_word(&mut ev, w);
        let stats = ev.wasm_stats();
        let obs = ev.trace().take();
        (text, stats, obs)
    };

    let (t1, s1, _) = run_in_fresh_session(&expr);
    assert_eq!(t1, r#""from-disk-v1""#);
    assert_eq!(s1.cache_misses, 1);
    assert_eq!(s1.disk_hits, 0);

    // Brand-new session and evaluator hit the on-disk memo cache and replay Obs::File.
    let (t2, s2, obs2) = run_in_fresh_session(&expr);
    assert_eq!(t2, r#""from-disk-v1""#);
    assert_eq!(s2.cache_hits, 1);
    assert_eq!(s2.disk_hits, 1);
    assert_eq!(s2.cache_misses, 0);
    assert!(
        obs2.iter().any(|o| matches!(o, Obs::File { path, .. } if path == data_file.as_os_str().as_encoded_bytes())),
        "disk memo hit must replay Obs::File into trace"
    );

    // Mutate the file on disk and verify a fresh session invalidates the cached entry.
    fs::write(&data_file, b"from-disk-v2-changed").expect("write v2");
    let (t3, s3, _) = run_in_fresh_session(&expr);
    assert_eq!(t3, r#""from-disk-v2-changed""#);
    assert_eq!(s3.cache_misses, 1);
    assert_eq!(s3.disk_hits, 0);
}

#[test]
fn lazy_arg_memoization_caches_without_forcing_throwing_siblings() {
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let wat = r#"
(module
  (import "env" "get_attr" (func $get_attr (param i32 i32 i32) (result i32)))
  (import "env" "get_int" (func $get_int (param i32) (result i64)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "good")
  (data (i32.const 16) "opt")

  (func (export "inc_good") (param $arg i32) (result i32)
    (local $good i32)
    (local $opt i32)
    (local.set $good (call $get_attr (local.get $arg) (i32.const 0) (i32.const 4)))
    (local.set $opt (call $get_attr (local.get $arg) (i32.const 16) (i32.const 3)))
    (if (result i32) (i32.ne (local.get $opt) (i32.const 0))
      (then
        (call $make_int
          (i64.add (call $get_int (local.get $good)) (call $get_int (local.get $opt)))))
      (else
        (call $make_int (i64.add (call $get_int (local.get $good)) (i64.const 1))))
    )
  )
)
"#;
    let wat_lit = nix_str(wat);

    let session = iets::session::Session::new();
    session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered = session.enter();
    let mut ev = EvalConfig::new().build();

    let e1 = format!(
        r#"builtins.wasm {{ wat = {wat_lit}; function = "inc_good"; }} {{ good = 41; poison = throw "must not force"; }}"#
    );
    let w1 = ev.eval_string(&e1, b"/").expect("first call");
    assert_eq!(format_word(&mut ev, w1), "42");
    assert_eq!(ev.wasm_stats().cache_misses, 1);
    assert_eq!(ev.wasm_stats().cache_hits, 0);

    // Second call with identical accessed attribute and a throwing sibling hits the lazy memo table.
    let w2 = ev.eval_string(&e1, b"/").expect("second call");
    assert_eq!(format_word(&mut ev, w2), "42");
    assert_eq!(ev.wasm_stats().cache_hits, 1);
    assert_eq!(ev.wasm_stats().cache_misses, 1);

    // Adding the previously absent "opt" attribute invalidates the AttrAbsent guard.
    let e2 = format!(
        r#"builtins.wasm {{ wat = {wat_lit}; function = "inc_good"; }} {{ good = 41; opt = 9; poison = throw "must not force"; }}"#
    );
    let w3 = ev.eval_string(&e2, b"/").expect("third call");
    assert_eq!(format_word(&mut ev, w3), "50");
    assert_eq!(ev.wasm_stats().cache_misses, 2);

    // Fresh session hits the lazy memo entry persisted on disk without forcing poison.
    drop(_entered);
    let session2 = iets::session::Session::new();
    session2.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered2 = session2.enter();
    let mut ev2 = EvalConfig::new().build();
    let w4 = ev2.eval_string(&e1, b"/").expect("disk lazy hit");
    assert_eq!(format_word(&mut ev2, w4), "42");
    assert_eq!(ev2.wasm_stats().disk_hits, 1);
    assert_eq!(ev2.wasm_stats().cache_misses, 0);
}

#[test]
fn path_exists_tracks_existence_memo_and_pure_confinement() {
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let proj_dir = tempfile::tempdir().expect("proj dir");
    let outside_dir = tempfile::tempdir().expect("outside dir");
    let outside_file = outside_dir.path().join("secret.txt");
    fs::write(&outside_file, b"outside").expect("write outside");

    let wat = r#"
(module
  (import "env" "path_exists" (func $path_exists (param i32) (result i32)))
  (import "env" "make_bool" (func $make_bool (param i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "exists") (param $p i32) (result i32)
    (call $make_bool (call $path_exists (local.get $p)))
  )
)
"#;
    let wat_lit = nix_str(wat);
    let target = proj_dir.path().join("build.rs");
    let expr = format!(
        r#"builtins.wasm {{ wat = {wat_lit}; function = "exists"; }} {}"#,
        target.display()
    );

    let session = iets::session::Session::new();
    session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered = session.enter();
    let mut ev = EvalConfig::new().trace(true).build();

    // Missing file returns false and records Obs::Stat(Missing), not Obs::Dir.
    let w1 = ev.eval_string(&expr, b"/").expect("absent 1");
    assert_eq!(format_word(&mut ev, w1), "false");
    assert_eq!(ev.wasm_stats().cache_misses, 1);
    let obs1 = ev.trace().take();
    assert!(
        obs1.iter().any(|o| matches!(
            o,
            Obs::Stat { path, kind, .. }
                if path == target.as_os_str().as_encoded_bytes()
                    && *kind == iets::trace::Kind::Missing
        )),
        "expected Obs::Stat(Missing) in trace: {obs1:?}"
    );
    assert!(
        !obs1.iter().any(|o| matches!(o, Obs::Dir { .. })),
        "path_exists must not list parent directories"
    );

    // Adding an unrelated sibling in the same directory must NOT invalidate the memo entry.
    fs::write(proj_dir.path().join("README.md"), b"unrelated").expect("write sibling");
    let w2 = ev.eval_string(&expr, b"/").expect("absent 2");
    assert_eq!(format_word(&mut ev, w2), "false");
    assert_eq!(ev.wasm_stats().cache_hits, 1);
    assert_eq!(ev.wasm_stats().cache_misses, 1);

    // Fresh session hits the disk memo entry and replays Obs::Stat(Missing).
    drop(_entered);
    let session2 = iets::session::Session::new();
    session2.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered2 = session2.enter();
    let mut ev2 = EvalConfig::new().trace(true).build();
    let w3 = ev2.eval_string(&expr, b"/").expect("absent disk hit");
    assert_eq!(format_word(&mut ev2, w3), "false");
    assert_eq!(ev2.wasm_stats().disk_hits, 1);
    assert_eq!(ev2.wasm_stats().cache_misses, 0);
    let obs3 = ev2.trace().take();
    assert!(obs3.iter().any(|o| matches!(
        o,
        Obs::Stat { path, kind, .. }
            if path == target.as_os_str().as_encoded_bytes()
                && *kind == iets::trace::Kind::Missing
    )));

    // Creating the probed file invalidates the memo entry and returns true.
    fs::write(&target, b"fn main() {}").expect("create build.rs");
    let w4 = ev2.eval_string(&expr, b"/").expect("present");
    assert_eq!(format_word(&mut ev2, w4), "true");
    assert_eq!(ev2.wasm_stats().cache_misses, 1);

    // Pure-mode confinement denies out-of-tree paths without poisoning impure memo cache.
    drop(_entered2);
    let outside_expr = format!(
        r#"builtins.wasm {{ wat = {wat_lit}; function = "exists"; }} {}"#,
        outside_file.display()
    );
    let pure_session = iets::session::Session::new();
    pure_session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered_pure = pure_session.enter();
    let mut pure_ev = EvalConfig::new()
        .pure(true)
        .project_root(Some(
            proj_dir.path().as_os_str().as_encoded_bytes().to_vec(),
        ))
        .build();
    let wp = pure_ev
        .eval_string(&outside_expr, b"/")
        .expect("pure outside");
    assert_eq!(format_word(&mut pure_ev, wp), "false");

    drop(_entered_pure);
    let impure_session = iets::session::Session::new();
    impure_session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered_impure = impure_session.enter();
    let mut impure_ev = EvalConfig::new().build();
    let wi = impure_ev
        .eval_string(&outside_expr, b"/")
        .expect("impure outside");
    assert_eq!(format_word(&mut impure_ev, wi), "true");
    assert_eq!(impure_ev.wasm_stats().disk_hits, 0);
}

#[test]
fn strict_flag_forces_lazy_arg_into_strict_memo_table() {
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let wat = r#"
(module
  (import "env" "get_attr" (func $get_attr (param i32 i32 i32) (result i32)))
  (import "env" "get_int" (func $get_int (param i32) (result i64)))
  (import "env" "make_int" (func $make_int (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "x")
  (func (export "inc_x") (param $arg i32) (result i32)
    (call $make_int
      (i64.add
        (call $get_int (call $get_attr (local.get $arg) (i32.const 0) (i32.const 1)))
        (i64.const 1)))
  )
)
"#;
    let wat_lit = nix_str(wat);

    let session = iets::session::Session::new();
    session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered = session.enter();
    let mut ev = EvalConfig::new().build();

    // Unforced thunk in argument enters strict memo table when strict = true.
    let e = format!(
        r#"builtins.wasm {{ wat = {wat_lit}; function = "inc_x"; strict = true; }} {{ x = 20 + 21; }}"#
    );
    let w1 = ev.eval_string(&e, b"/").expect("strict 1");
    assert_eq!(format_word(&mut ev, w1), "42");
    assert_eq!(ev.wasm_stats().cache_misses, 1);

    let w2 = ev.eval_string(&e, b"/").expect("strict 2");
    assert_eq!(format_word(&mut ev, w2), "42");
    assert_eq!(ev.wasm_stats().cache_hits, 1);

    // Fresh session hits the strict disk entry for the same unforced thunk expression.
    drop(_entered);
    let session2 = iets::session::Session::new();
    session2.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered2 = session2.enter();
    let mut ev2 = EvalConfig::new().build();
    let w3 = ev2.eval_string(&e, b"/").expect("strict disk hit");
    assert_eq!(format_word(&mut ev2, w3), "42");
    assert_eq!(ev2.wasm_stats().disk_hits, 1);

    // Non-Boolean strict fails with a type error.
    let bad = format!(
        r#"builtins.wasm {{ wat = {wat_lit}; function = "inc_x"; strict = 1; }} {{ x = 1; }}"#
    );
    let err = ev2.eval_string(&bad, b"/").expect_err("non-bool strict");
    assert!(
        err.msg.contains("must be a Boolean"),
        "unexpected error: {}",
        err.msg
    );

    // strict = true forces sibling thunks so a throwing sibling propagates its error.
    let poison = format!(
        r#"builtins.wasm {{ wat = {wat_lit}; function = "inc_x"; strict = true; }} {{ x = 1; boom = throw "strict-boom"; }}"#
    );
    let err = ev2.eval_string(&poison, b"/").expect_err("strict boom");
    assert!(
        err.msg.contains("strict-boom"),
        "unexpected error: {}",
        err.msg
    );

    // Lazy memo holds more than the old 8-entry limit per (module, fn).
    let mut ev3 = EvalConfig::new().build();
    for i in 0..16 {
        let lazy_e = format!(
            r#"builtins.wasm {{ wat = {wat_lit}; function = "inc_x"; }} {{ x = {i} + 0; unused = throw "lazy"; }}"#
        );
        let w = ev3.eval_string(&lazy_e, b"/").expect("lazy fill");
        assert_eq!(format_word(&mut ev3, w), format!("{}", i + 1));
    }
    assert_eq!(ev3.wasm_stats().cache_misses, 16);
    for i in 0..16 {
        let lazy_e = format!(
            r#"builtins.wasm {{ wat = {wat_lit}; function = "inc_x"; }} {{ x = {i} + 0; unused = throw "lazy"; }}"#
        );
        let w = ev3.eval_string(&lazy_e, b"/").expect("lazy hit");
        assert_eq!(format_word(&mut ev3, w), format!("{}", i + 1));
    }
    assert_eq!(ev3.wasm_stats().cache_hits, 16);
    assert_eq!(ev3.wasm_stats().cache_misses, 16);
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

const READ_TXT: &str = r#"
(module
  (import "env" "read_file_v2" (func $read_file_v2 (param i32) (result i64)))
  (import "env" "make_string" (func $make_string (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  (func (export "nix_wasm_alloc") (param $size i32) (param $align i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $size)))
    (local.get $ptr))
  (func (export "read_txt") (param $p i32) (result i32)
    (local $packed i64)
    (local.set $packed (call $read_file_v2 (local.get $p)))
    (call $make_string
      (i32.wrap_i64 (local.get $packed))
      (i32.wrap_i64 (i64.shr_u (local.get $packed) (i64.const 32))))))
"#;

/// An entry an impure evaluation stored read a file a pure one may not:
/// the pure evaluation misses and is denied, as it is without the memo.
#[test]
fn a_memo_hit_applies_pure_admission() {
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let project = tempfile::tempdir().expect("project");
    let outside = tempfile::tempdir().expect("outside");
    let data = outside.path().join("secret.txt");
    fs::write(&data, b"secret").expect("write");
    let expr = format!(
        r#"builtins.wasm {{ wat = {}; function = "read_txt"; }} {}"#,
        nix_str(READ_TXT),
        data.display()
    );
    {
        let session = iets::session::Session::new();
        session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
        let _entered = session.enter();
        let mut ev = EvalConfig::new().build();
        let w = ev.eval_string(&expr, b"/").expect("impure read");
        assert_eq!(format_word(&mut ev, w), r#""secret""#);
    }
    let session = iets::session::Session::new();
    session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered = session.enter();
    let root = project.path().as_os_str().as_encoded_bytes();
    let mut ev = EvalConfig::new()
        .pure(true)
        .project_root(Some(root.to_vec()))
        .build();
    let err = ev.eval_string(&expr, root).expect_err("denied");
    assert!(
        err.msg.contains("forbidden in pure evaluation"),
        "{}",
        err.msg
    );
    assert_eq!(ev.wasm_stats().disk_hits, 0);
}

/// A guest that only tests whether `get_attr` found an attribute depends on
/// its presence, so an argument without it misses.
#[test]
fn a_found_attribute_guards_the_entry() {
    let wat = r#"(module
  (import "env" "get_attr" (func $get (param i32 i32 i32) (result i32)))
  (import "env" "get_int" (func $int (param i32) (result i64)))
  (import "env" "make_int" (func $mk (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "modeopt")
  (func (export "f") (param $a i32) (result i32)
    (call $mk (i64.add
      (call $int (call $get (local.get $a) (i32.const 0) (i32.const 4)))
      (select (i64.const 100) (i64.const 0)
        (call $get (local.get $a) (i32.const 4) (i32.const 3)))))))"#;
    let expr = format!(
        r#"let f = builtins.wasm {{ wat = {}; function = "f"; }};
        in [ (f {{ mode = 1; opt = 5; z = throw "z"; }}) (f {{ mode = 1; z = throw "z"; }}) ]"#,
        nix_str(wat)
    );
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let session = iets::session::Session::new();
    session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
    let _entered = session.enter();
    let mut ev = EvalConfig::new().build();
    let w = ev.eval_string(&expr, b"/").expect("eval");
    let w = ev.force_deep(w).expect("force");
    assert_eq!(format_word(&mut ev, w), "[ 101 1 ]");
}

/// In a pure evaluation iets resolves a path's links itself, so the read
/// names the target: a link that moves to another target is a miss even
/// though the old target did not change.
#[cfg(unix)]
#[test]
fn a_moved_link_is_a_memo_miss() {
    let dir = tempfile::tempdir().expect("project");
    for (sub, text) in [("a", "A"), ("b", "B")] {
        fs::create_dir(dir.path().join(sub)).expect("mkdir");
        fs::write(dir.path().join(sub).join("f"), text).expect("write");
    }
    let current = dir.path().join("current");
    symlink("a", &current).expect("symlink");
    let root = dir.path().as_os_str().as_encoded_bytes();
    let mut ev = EvalConfig::new()
        .pure(true)
        .project_root(Some(root.to_vec()))
        .build();
    let expr = format!(
        r#"builtins.wasm {{ wat = {}; function = "read_txt"; }} {}/f"#,
        nix_str(READ_TXT),
        current.display()
    );
    let first = ev.eval_string(&expr, root).expect("first");
    assert_eq!(format_word(&mut ev, first), r#""A""#);
    fs::remove_file(&current).expect("unlink");
    symlink("b", &current).expect("symlink");
    let second = ev.eval_string(&expr, root).expect("second");
    assert_eq!(format_word(&mut ev, second), r#""B""#);
}

/// `strict = true` forces the whole argument, also past a part with no CBOR
/// form such as a function.
#[test]
fn strict_forces_the_whole_argument() {
    let wat = r#"(module
  (import "env" "make_int" (func $mk (param i64) (result i32)))
  (memory (export "memory") 1)
  (func (export "one") (param i32) (result i32) (call $mk (i64.const 1))))"#;
    let err = eval_err(&format!(
        r#"builtins.wasm {{ wat = {}; function = "one"; strict = true; }} {{ a = x: x; z = throw "strict-boom"; }}"#,
        nix_str(wat)
    ));
    assert!(err.msg.contains("strict-boom"), "{}", err.msg);
}

/// A lazy entry's reads are checked before its guards: once the selector
/// file changed, the guard through the attribute it named would throw, but
/// a fresh call takes another attribute.
#[test]
fn a_stale_guard_path_is_a_miss_not_an_error() {
    let dir = tempfile::tempdir().expect("dir");
    let sel = dir.path().join("sel.txt");
    fs::write(&sel, "a").expect("write");
    let wat = r#"(module
  (import "env" "get_attr" (func $get (param i32 i32 i32) (result i32)))
  (import "env" "read_file_v2" (func $read (param i32) (result i64)))
  (import "env" "get_int" (func $int (param i32) (result i64)))
  (import "env" "make_int" (func $mk (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "sel")
  (data (i32.const 8) "v")
  (global $bump (mut i32) (i32.const 4096))
  (func (export "nix_wasm_alloc") (param $size i32) (param $align i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $size)))
    (local.get $ptr))
  (func (export "pick") (param $a i32) (result i32)
    (local $name i64)
    (local.set $name (call $read (call $get (local.get $a) (i32.const 0) (i32.const 3))))
    (call $mk (call $int (call $get
      (call $get (local.get $a)
        (i32.wrap_i64 (local.get $name))
        (i32.wrap_i64 (i64.shr_u (local.get $name) (i64.const 32))))
      (i32.const 8) (i32.const 1))))))"#;
    // one evaluation reads a file once, so the change comes between two
    // that share the disk memo
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let call = |attrs: &str| {
        let session = iets::session::Session::new();
        session.set_cache_dir(cache_dir.path().to_str().expect("utf8"));
        let _entered = session.enter();
        let mut ev = EvalConfig::new().build();
        let expr = format!(
            r#"builtins.wasm {{ wat = {}; function = "pick"; }} {{ sel = {}; {attrs} }}"#,
            nix_str(wat),
            sel.display()
        );
        let w = ev.eval_string(&expr, b"/").expect("eval");
        format_word(&mut ev, w)
    };
    assert_eq!(call(r#"a.v = 1; b = throw "b-boom";"#), "1");
    fs::write(&sel, "b").expect("write");
    // the entry's guard on `a.v` would force `a`, which now throws
    assert_eq!(call(r#"a = throw "a-boom"; b.v = 2;"#), "2");
}
