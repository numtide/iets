//! The event stream: the groups a run names, one JSON object per store add,
//! and silence when nobody asked for it.

mod hermetic;

use hermetic::{Iets, bin};
#[cfg(not(target_os = "wasi"))]
use iets::sys::path_to_internal;
use rstest::rstest;
use std::path::Path;
use std::process::Output;
use std::{env, fs};
use tempfile::tempdir;

/// `p` as a Nix path expression: a path literal cannot hold the colon of a
/// drive, so this goes through the evaluator's `/C:/...` form on Windows.
#[cfg(not(target_os = "wasi"))]
fn nix_path(p: &Path) -> String {
    let internal = String::from_utf8(path_to_internal(p)).expect("utf-8 path");
    // `${` in a temporary directory's name is text, not interpolation
    let quoted = serde_json::to_string(&internal).expect("json escape");
    format!("(/. + {})", quoted.replace("${", "\\${"))
}

fn eval_args(bin: &Iets, extra: &[&str], expr: &str, groups: Option<&str>) -> Output {
    let mut c = bin.cmd();
    c.args(["eval", "--no-cache", "--raw"])
        .args(extra)
        .args(["-E", expr])
        .env_remove("IETS_EVENTS_TO");
    match groups {
        Some(v) => c.env("IETS_EVENTS", v),
        None => c.env_remove("IETS_EVENTS"),
    };
    c.output().expect("run iets")
}

/// `groups` is `IETS_EVENTS`; the sink stays stderr, which is its default.
fn eval(bin: &Iets, expr: &str, groups: Option<&str>) -> Output {
    eval_args(bin, &[], expr, groups)
}

fn stderr(bin: &Iets, expr: &str, groups: Option<&str>) -> String {
    let o = eval(bin, expr, groups);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stderr).into_owned()
}

const TO_FILE: &str = r#""${builtins.toFile "t" "hi"}""#;

#[rstest]
fn a_text_add_names_its_size_and_its_position(bin: Iets) {
    let err = stderr(&bin, TO_FILE, Some("store"));
    let line = err.lines().next().unwrap_or_default();
    assert!(line.contains(r#""event":"store-add""#), "{err}");
    assert!(line.contains(r#""kind":"text""#), "{err}");
    assert!(line.contains(r#""size":2"#), "{err}");
    assert!(line.contains(r#""from":"text""#), "{err}");
    assert!(line.contains("-t\""), "{err}");
    assert!(line.contains(r#""at":"«string»:1:4""#), "{err}");
}

#[rstest]
fn a_tree_add_names_the_local_path_it_copied(bin: Iets) {
    // A Nix path has forward slashes, and a drive is its first component
    let native = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").replace('\\', "/");
    let src = if native.starts_with('/') {
        native
    } else {
        format!("/{native}")
    };
    // A path literal cannot hold the colon of a drive
    let err = stderr(&bin, &format!(r#""${{/. + "{src}"}}""#), Some("store"));
    assert!(err.contains(r#""kind":"tree""#), "{err}");
    // `from` is where the file is on disk, written as a JSON string
    let on_disk = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let on_disk = on_disk.display().to_string().replace('\\', "\\\\");
    assert!(err.contains(&format!(r#""from":"{on_disk}""#)), "{err}");
}

#[rstest]
fn all_takes_the_cold_groups(bin: Iets) {
    assert!(stderr(&bin, TO_FILE, Some("all")).contains("store-add"));
    assert!(stderr(&bin, TO_FILE, Some("store,fetch")).contains("store-add"));
}

#[rstest]
fn a_group_nobody_named_says_nothing(bin: Iets) {
    assert_eq!(stderr(&bin, TO_FILE, None), "");
    assert_eq!(stderr(&bin, TO_FILE, Some("fetch")), "");
    assert_eq!(stderr(&bin, TO_FILE, Some("")), "");
}

#[rstest]
fn a_group_that_does_not_exist_is_a_settings_error(bin: Iets) {
    let o = eval(&bin, TO_FILE, Some("store,stor"));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("IETS_EVENTS: 'stor' is not an event group"),
        "{err}"
    );
    assert!(err.contains("all, syntax"), "{err}");
    assert_ne!(o.status.code(), Some(0), "{err}");
}

#[rstest]
fn the_sink_is_its_own_knob(bin: Iets) {
    let dir = tempdir().unwrap();
    let file = dir.path().join("e.jsonl");
    let o = bin
        .cmd()
        .args(["eval", "--no-cache", "--raw", "-E", TO_FILE])
        .env("IETS_EVENTS", "store")
        .env("IETS_EVENTS_TO", &file)
        .output()
        .expect("run iets");
    assert_eq!(o.status.code(), Some(0));
    assert!(
        o.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let written = fs::read_to_string(&file).expect("the events file");
    assert!(written.contains(r#""event":"store-add""#), "{written}");
}

#[cfg(not(target_os = "wasi"))]
#[rstest]
fn wasm_events_and_stats_report_calls_and_hits(bin: Iets) {
    let dir = tempdir().expect("tempdir");
    let wasm = wat::parse_str(
        r#"(module
          (import "nix_eval_v1" "input_read" (func $in (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (func (export "inc") (param $len i32)
            (drop (call $in (i32.const 0) (i32.const 0) (local.get $len)))
            (i32.store8 (i32.const 1) (i32.add (i32.load8_u (i32.const 1)) (i32.const 1)))
            (call $out (i32.const 0) (local.get $len))))"#,
    )
    .expect("compile wat");
    let mod_path = dir.path().join("inc.wasm");
    fs::write(&mod_path, wasm).expect("write wasm");
    let expr = format!(
        r#"let f = builtins.wasm {{ path = {}; function = "inc"; }}; in toString ((f 41) + (f 41))"#,
        nix_path(&mod_path)
    );
    let o = eval_args(&bin, &["--impure"], &expr, Some("wasm"));
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let err = String::from_utf8(o.stderr).expect("utf-8 stderr");
    let mut hits: Vec<String> = err
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["event"] == "wasm-call")
        .map(|v| {
            assert_eq!(v["function"], "inc", "{v}");
            v["hit"].as_str().expect("a hit kind").to_string()
        })
        .collect();
    hits.sort();
    assert_eq!(hits, ["memory", "miss"], "{err}");

    let o = bin
        .cmd()
        .args(["eval", "--impure", "--no-cache", "--raw", "-E", &expr])
        .env("IETS_STATS", "1")
        .env_remove("IETS_EVENTS")
        .output()
        .expect("run iets");
    assert_eq!(o.status.code(), Some(0));
    let stats_err = String::from_utf8_lossy(&o.stderr);
    assert!(
        stats_err.contains("wasm: calls=2 hits=1 (disk=0) misses=1"),
        "{stats_err}"
    );
}

/// A call that loads but fails still reports its event, as an `error`.
#[cfg(not(target_os = "wasi"))]
#[rstest]
fn a_failed_wasm_call_reports_an_error_event(bin: Iets) {
    let dir = tempdir().expect("tempdir");
    let wasm = wat::parse_str(
        r#"(module
          (memory (export "memory") 1)
          (func (export "f") (param i32) unreachable))"#,
    )
    .expect("compile wat");
    let mod_path = dir.path().join("trap.wasm");
    fs::write(&mod_path, wasm).expect("write wasm");
    let expr = format!(
        r#"builtins.wasm {{ path = {}; function = "f"; }} null"#,
        nix_path(&mod_path)
    );
    let o = eval_args(&bin, &["--impure"], &expr, Some("wasm"));
    assert_ne!(o.status.code(), Some(0));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains(r#""event":"wasm-call""#), "{err}");
    assert!(err.contains(r#""hit":"error""#), "{err}");
}
