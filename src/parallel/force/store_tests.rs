use std::fs;

use super::ahead;
use crate::eval::{EvalConfig, EvalResult, Evaluator, Pos};
use crate::lint::{Config, Level, Scope};
use crate::parallel;
use crate::runtime::{Cell, Word};
use crate::store::hash::{HashAlgo, hash_bytes};
use crate::store::nar;
use crate::store::path::make_text_path;
use crate::trace::Obs;
use crate::{sys, treestore};
use rstest::rstest;

fn to_file_and_probe(ev: &mut Evaluator, probe: &str) -> &'static [Cell] {
    // Embed a context-free name. Obtaining it from toFile inside this
    // evaluation would demand the very publication we want to observe.
    let unique = tempfile::tempdir().unwrap();
    let name = unique.path().file_name().unwrap().to_str().unwrap();
    let path = make_text_path(
        name,
        &hash_bytes(HashAlgo::Sha256, b"contents"),
        &Default::default(),
    )
    .unwrap();
    let base = path.base_name();
    let expr = format!(
        r#"let target = builtins.storeDir + "/{base}"; in [ (builtins.toFile "{name}" "contents") ({probe}) ]"#
    );
    ev.eval_string(&expr, b"/")
        .unwrap()
        .as_list()
        .unwrap()
        .cells()
}

#[test]
fn context_free_probe_observes_to_file_in_demand_order() {
    for pure in [true, false] {
        for producer_first in [false, true] {
            let ev = EvalConfig::new().pure(pure).build();
            let exists = parallel::try_run(2, ev, move |ev| {
                let cells = to_file_and_probe(ev, "builtins.pathExists target");
                if producer_first {
                    ahead(ev, 1..2, |i| &cells[i], None);
                    ev.force_cell(&cells[0]).unwrap();
                } else {
                    ahead(ev, 0..1, |i| &cells[i], None);
                }
                ev.force_cell(&cells[1]).unwrap() == Word::TRUE
            })
            .unwrap();
            assert_eq!(exists, producer_first, "pure = {pure}");
        }
    }
}

#[test]
fn speculative_source_copy_does_not_publish() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("speculative-input");
    fs::write(&file, sys::path_to_internal(dir.path())).unwrap();
    let hash = nar::nar_hash(&file).unwrap();
    let sp = treestore::store_path("speculative-input", &hash).unwrap();
    for producer in [
        "builtins.path { path = ./speculative-input; }",
        "builtins.filterSource (_: _: true) ./speculative-input",
        r#""${./speculative-input}""#,
    ] {
        let base = sys::path_to_internal(dir.path());
        let probe = format!(
            r#"builtins.pathExists (builtins.storeDir + "/{}")"#,
            sp.base_name()
        );
        let expr = format!("[ ({producer}) ({probe}) ({probe}) ]");
        let ev = EvalConfig::new().pure(false).build();
        let observed = parallel::try_run(2, ev, move |ev| {
            let cells = ev
                .eval_string(&expr, &base)
                .unwrap()
                .as_list()
                .unwrap()
                .cells();
            ahead(ev, 0..1, |i| &cells[i], None);
            let before = ev.force_cell(&cells[1]).unwrap() == Word::TRUE;
            ev.force_cell(&cells[0]).unwrap();
            let after = ev.force_cell(&cells[2]).unwrap() == Word::TRUE;
            (before, after)
        })
        .unwrap();
        assert_eq!(observed, (false, true), "{producer}");
    }
}

#[test]
fn an_invalid_store_name_can_finish_on_a_helper() {
    let ev = EvalConfig::new().pure(false).build();
    parallel::try_run(2, ev, |ev| {
        let list = ev.eval_string(
            r#"[ (builtins.pathExists (builtins.storeDir + "/not-a-store-path/no-such-file")) ]"#,
            b"/",
        ).unwrap();
        let cells = list.as_list().unwrap().cells();
        let probe = cells[0].get();
        ahead(ev, 0..1, |i| &cells[i], None);
        assert_eq!(probe.thunk_state_cell().get(), Word::SPECULATED);
        assert_eq!(ev.force_cell(&cells[0]).unwrap(), Word::FALSE);
    })
    .unwrap();
}

#[rstest]
fn shared_source_copy_reports_at_first_demand(
    #[values("dir-copy-unfiltered", "git-in-source", "large-source-copy")] lint: &'static str,
) {
    let dir = tempfile::tempdir().unwrap();
    for tree in ["a/tree/.git", "b/tree/.git"] {
        fs::create_dir_all(dir.path().join(tree)).unwrap();
    }
    let file = dir.path().join("copies.nix");
    for (level, allow_first, allow_later) in [
        (Level::Warn, false, false),
        (Level::Error, true, false),
        (Level::Error, false, true),
    ] {
        let allow = format!("# iets: allow {lint}\n");
        let first = if allow_first { &allow[..] } else { "" };
        let later = if allow_later { &allow[..] } else { "" };
        let a = r#"  "${./a/tree}""#;
        let b = r#"  "${./b/tree}""#;
        fs::write(
            &file,
            format!("[\n{first}{a}\n{first}{b}\n{later}{a}\n{later}{b}\n]"),
        )
        .unwrap();
        let mut cfg = Config {
            scope: Scope::All,
            max_bytes: 1,
            ..Config::default()
        };
        cfg.set("all", Level::Off).unwrap();
        cfg.set(lint, level).unwrap();
        let ev = EvalConfig::new().pure(false).lints(cfg).trace(true).build();
        let file = sys::path_to_internal(&file);
        let records = parallel::try_run(2, ev, move |ev| -> EvalResult<_> {
            let v = ev.eval_file(&file, Pos::NONE)?;
            let cells = v.as_list().unwrap().cells();
            // Speculate on each later occurrence before demanding either first use.
            for i in 2..4 {
                ahead(ev, i..i + 1, |i| &cells[i], None);
            }
            assert!(
                !ev.trace()
                    .take()
                    .iter()
                    .any(|o| matches!(o, Obs::Tree { .. }))
            );
            if allow_later {
                let error = ev.force_cell(&cells[0]).unwrap_err();
                assert!(error.msg.contains(lint), "{error:?}");
                assert!(ev.describe_pos(error.pos).ends_with("copies.nix:2:3"));
            } else {
                for cell in cells {
                    ev.force_cell(cell)?;
                }
            }
            Ok(ev.lints.records())
        })
        .unwrap()
        .unwrap();
        if level == Level::Warn {
            assert_eq!(records.len(), 2, "{records:?}");
            assert!(records[0].contains("copies.nix:2:3"), "{records:?}");
            assert!(records[1].contains("copies.nix:3:3"), "{records:?}");
        } else {
            assert!(records.is_empty(), "{records:?}");
        }
    }
}
