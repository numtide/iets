use iets_e2e::hermetic;

use hermetic::{Iets, bin, ok, stderr};
use rstest::rstest;
use serde_json::Value;
use std::process::Command;

fn eval(bin: &Iets) -> Command {
    let mut c = bin.cmd();
    c.args(["eval", "--workers", "1", "-E", "(x: x + 1) 1"]);
    c
}

#[rstest]
fn stats_default_to_plain(bin: Iets) {
    let err = stderr(&ok(eval(&bin).env("IETS_STATS", "1")));
    assert!(err.contains(" calls=1 "), "{err}");
}

#[rstest]
fn format_alone_does_not_enable_stats(bin: Iets) {
    let o = ok(eval(&bin).env("IETS_STATS_FORMAT", "json"));
    assert!(o.stderr.is_empty(), "{}", stderr(&o));
}

#[rstest]
fn unknown_format_is_rejected(bin: Iets) {
    let o = eval(&bin).env("IETS_STATS_FORMAT", "xml").output().unwrap();
    assert!(!o.status.success());
    assert!(stderr(&o).contains("IETS_STATS_FORMAT: 'xml'"));
}

#[rstest]
fn json_stats_are_one_line_per_evaluation(bin: Iets) {
    let mut c = eval(&bin);
    c.env("IETS_STATS", "1").env("IETS_STATS_FORMAT", "json");
    let o = ok(&mut c);
    assert_eq!(o.stdout, b"2\n");
    assert_eq!(stderr(&o).lines().count(), 1);
    let stats: Value = serde_json::from_slice(&o.stderr).unwrap();
    assert_eq!(stats["calls"], 1);
    #[cfg(not(target_os = "wasi"))]
    assert!(stats["mimalloc"].is_object());
    assert!(stats.get("census").is_none());

    assert!(ok(&mut c).stderr.is_empty());
    let fresh = ok(c.arg("--no-tracing-cache"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fresh.stderr).unwrap()["calls"],
        1
    );
}

#[rstest]
fn level_two_includes_the_census_in_json(bin: Iets) {
    let o = ok(eval(&bin)
        .args(["--log-format", "internal-json"])
        .env("IETS_STATS", "2")
        .env("IETS_STATS_FORMAT", "json"));
    let err = stderr(&o);
    let line = err.lines().find(|l| l.starts_with('{')).unwrap();
    let stats: Value = serde_json::from_str(line).unwrap();
    let census = stats["census"].as_str().unwrap();
    #[cfg(feature = "stats2")]
    assert!(census.contains("--- census (IETS_STATS=2) ---"));
    #[cfg(not(feature = "stats2"))]
    assert!(census.contains("build with --features stats2"));
}
