//! Tests of `iets eval-jobs --format proto`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::Stdio;

use buffa::bytes::Bytes;
use buffa::encoding::decode_varint;
use buffa::{EnumValue, Message, MessageView};
use iets::jobs::proto::pb::eval_event::Event;
use iets::jobs::proto::pb::output::Kind as OutputKind;
use iets::jobs::proto::pb::source_node::{ContentAddress, Origin};
use iets::jobs::proto::pb::{self, ContentAddressMethod, HashAlgorithm};
use iets::store::drv::{Derivation, DerivationOutput, InputNode};
use iets::store::hash::{Hash, HashAlgo, hash_bytes, nix32_encode};
use iets::store::path::{IngestionMethod, StorePath};
use iets_e2e::hermetic::{Iets, bin, ok, stderr};
use rstest::rstest;

const JOBS: &str = r#"
let
  drv = attrs: derivation ({ system = "x86_64-linux"; builder = "/bin/sh"; } // attrs);
  text = builtins.toFile "text" "names ${./src/keep}";
  empty = builtins.toFile "empty" "";
  flat = builtins.path { name = "flat"; path = ./src/keep; recursive = false; };
  fixed = drv {
    name = "fixed";
    outputHash = builtins.hashString "sha256" "";
    outputHashAlgo = "sha256";
    outputHashMode = "recursive";
  };
  floating = drv {
    name = "floating";
    __contentAddressed = true;
    outputHashAlgo = "sha256";
    outputHashMode = "recursive";
  };
  producer = drv {
    name = "produced.drv";
    __contentAddressed = true;
    outputHashAlgo = "sha256";
    outputHashMode = "text";
  };
in {
  a = drv {
    name = "a";
    args = [ "-c" text empty flat ];
    outputs = [ "out" "dev" ];
    allowSubstitutes = false;
    preferLocalBuild = true;
    filtered = builtins.path {
      name = "filtered";
      path = ./src;
      filter = path: _: baseNameOf path != "drop";
    };
    inherit fixed;
  } // { meta.description = "a job"; };
  b = drv {
    name = "b";
    __structuredAttrs = true;
    requiredSystemFeatures = [ "kvm" ];
    allowSubstitutes = false;
    preferLocalBuild = true;
    inherit floating;
    dynamic = builtins.outputOf producer.outPath "out";
    recipe = builtins.unsafeDiscardOutputDependency fixed.drvPath;
  };
  broken = throw "no such job";
}
"#;

fn write_jobs(dir: &Path) {
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/keep"), "keep").unwrap();
    fs::write(dir.join("src/drop"), "drop").unwrap();
    fs::write(dir.join("jobs.nix"), JOBS).unwrap();
}

fn decode(mut bytes: &[u8]) -> Vec<Event> {
    let mut events = Vec::new();
    while !bytes.is_empty() {
        let event = pb::EvalEvent::decode_length_delimited(&mut bytes).unwrap();
        events.push(event.event.unwrap());
    }
    events
}

fn store_path(p: &pb::StorePath) -> StorePath {
    let digest = p.digest.as_ref().expect("store path digest");
    let name = p.name.as_deref().expect("store path name");
    assert_eq!(digest.len(), 20, "expected raw 20-byte digest");
    let base = format!("{}-{name}", nix32_encode(digest));
    StorePath::from_base_name(&base).unwrap()
}

fn hash_algo(a: EnumValue<HashAlgorithm>) -> HashAlgo {
    match a {
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_MD5) => HashAlgo::Md5,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_SHA1) => HashAlgo::Sha1,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_SHA256) => HashAlgo::Sha256,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_SHA512) => HashAlgo::Sha512,
        EnumValue::Known(HashAlgorithm::HASH_ALGORITHM_BLAKE3) => HashAlgo::Blake3,
        other => panic!("unexpected hash algorithm: {other:?}"),
    }
}

fn method(m: EnumValue<ContentAddressMethod>) -> IngestionMethod {
    match m {
        EnumValue::Known(ContentAddressMethod::CONTENT_ADDRESS_METHOD_FLAT) => {
            IngestionMethod::Flat
        }
        EnumValue::Known(ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE) => {
            IngestionMethod::Recursive
        }
        EnumValue::Known(ContentAddressMethod::CONTENT_ADDRESS_METHOD_TEXT) => {
            IngestionMethod::Text
        }
        other => panic!("unexpected content address method: {other:?}"),
    }
}

fn output(drv_name: &str, o: &pb::Output) -> DerivationOutput {
    match o.kind.as_ref().expect("output kind") {
        OutputKind::InputAddressed(ia) => {
            DerivationOutput::InputAddressed(store_path(ia.store_path.as_option().unwrap()))
        }
        OutputKind::Fixed(f) => {
            let d = f.digest.as_option().unwrap();
            let got = store_path(f.store_path.as_option().unwrap());
            let out = DerivationOutput::Fixed {
                method: method(f.method.unwrap()),
                hash: Hash::from_bytes(hash_algo(d.algorithm.unwrap()), d.value.as_ref().unwrap())
                    .unwrap(),
            };
            assert_eq!(
                out.path(drv_name, o.name.as_deref().unwrap()).unwrap(),
                Some(got)
            );
            out
        }
        OutputKind::FloatingCa(ca) => DerivationOutput::CaFloating {
            method: method(ca.method.unwrap()),
            algo: hash_algo(ca.hash_algorithm.unwrap()),
        },
        OutputKind::Deferred(_) => DerivationOutput::Deferred,
    }
}

fn input(s: &pb::OutputSelection) -> InputNode {
    InputNode {
        outputs: s.outputs.iter().cloned().collect(),
        children: (s.dynamic.iter())
            .map(|d| {
                (
                    d.output.clone().unwrap(),
                    input(d.selection.as_option().unwrap()),
                )
            })
            .collect(),
    }
}

/// `paths` maps the handles of earlier nodes to their store paths.
fn derivation(name: String, b: &pb::BuildNode, paths: &HashMap<u32, StorePath>) -> Derivation {
    let outputs = (b.outputs.iter())
        .map(|o| (o.name.clone().unwrap(), output(&name, o)))
        .collect();
    Derivation {
        name,
        outputs,
        input_srcs: b
            .input_source_handles
            .iter()
            .map(|h| paths[h].clone())
            .collect(),
        input_drvs: (b.input_builds.iter())
            .map(|i| {
                let used = input(i.selection.as_option().unwrap());
                (paths[&i.handle.unwrap()].clone(), used)
            })
            .collect(),
        platform: b.system.clone().unwrap(),
        builder: String::from_utf8(b.builder.as_ref().unwrap().to_vec()).unwrap(),
        args: b.args.iter().map(|a| a.to_vec()).collect(),
        env: (b.env.iter())
            .map(|v| {
                (
                    String::from_utf8(v.name.as_ref().unwrap().to_vec()).unwrap(),
                    v.value.as_ref().unwrap().to_vec(),
                )
            })
            .collect(),
        structured_attrs: b
            .structured_attrs_json
            .as_ref()
            .map(|s| String::from_utf8(s.to_vec()).unwrap()),
    }
}

#[rstest]
fn the_stream_rebuilds_every_drv_file(bin: Iets) {
    assert!(!pb::FILE_DESCRIPTOR_SET.is_empty());
    let work = tempfile::tempdir().unwrap();
    write_jobs(work.path());
    let dump = work.path().join("drvs");
    let run = |dump_dir: Option<&Path>| {
        let mut c = bin.cmd();
        c.current_dir(work.path())
            .args(["eval-jobs", "--format", "proto", "--impure", "--meta"])
            .arg("--provenance");
        if let Some(d) = dump_dir {
            c.arg("--dump-drvs").arg(d);
        }
        ok(c.arg("jobs.nix")).stdout
    };
    let stdout = run(Some(&dump));
    // Two runs over the same inputs produce identical wire bytes.
    assert_eq!(stdout, run(None));

    // The first frame also decodes through the generated zero-copy view.
    let mut rest = stdout.as_slice();
    let first_len = usize::try_from(decode_varint(&mut rest).unwrap()).unwrap();
    let view = pb::EvalEventView::decode_view(&rest[..first_len]).unwrap();
    assert!(view.event.is_some());

    let events = decode(&stdout);
    assert!(
        matches!(&events[0], Event::Header(h) if h.store_dir.as_deref() == Some("/nix/store") && h.input_store_dir.is_some())
    );
    let summary = pb::EvalSummary {
        tree_complete: Some(true),
        source_count: Some(6),
        build_count: Some(5),
        target_count: Some(2),
        error_count: Some(1),
        ..Default::default()
    };
    assert_eq!(events.last(), Some(&Event::Summary(Box::new(summary))));

    // Filled in stream order, so a reference to a later node panics.
    let mut paths = HashMap::new();
    let mut rebuilt = BTreeMap::new();
    let mut sources = BTreeMap::new();
    let mut builds = BTreeMap::new();
    let mut targets = Vec::new();
    for event in events {
        match event {
            Event::Source(s) => {
                if let Some(ContentAddress::Text(t)) = &s.content_address {
                    assert!(t.reference_handles.iter().all(|h| paths.contains_key(h)));
                }
                let path = store_path(s.store_path.as_option().unwrap());
                sources.insert(path.name().to_string(), *s.clone());
                assert!(paths.insert(s.handle.unwrap(), path).is_none());
            }
            Event::Build(b) => {
                let path = store_path(b.drv_path.as_option().unwrap());
                let name = Derivation::name_from_path(&path).unwrap().to_string();
                let drv = derivation(name, &b, &paths);
                rebuilt.insert(path.base_name().to_string(), drv.unparse().unwrap());
                builds.insert(drv.name, *b.clone());
                assert!(paths.insert(b.handle.unwrap(), path).is_none());
            }
            Event::Target(t) => {
                let position = t.position.as_option().unwrap();
                assert!(
                    position.file.as_deref().unwrap().ends_with("jobs.nix"),
                    "{position:?}"
                );
                let line = JOBS
                    .lines()
                    .nth(position.line.unwrap() as usize - 1)
                    .unwrap();
                let definition = &line[position.column.unwrap() as usize - 1..];
                assert_eq!(definition, format!("name = \"{}\";", t.attr_path[0]));
                let name = paths[&t.handle.unwrap()].name().to_string();
                targets.push((t.attr_path, name, t.meta_json.unwrap()));
            }
            Event::Error(e) => {
                assert_eq!(e.attr_path, ["broken"]);
                let msg = e.message.as_deref().unwrap();
                assert!(msg.contains("no such job"), "{msg}");
                assert_eq!(e.fatal, Some(false));
            }
            Event::Header(_) | Event::Summary(_) => {}
        }
    }
    let target = |attr: &str, meta: &str| {
        let drv = format!("{attr}.drv");
        (vec![attr.to_string()], drv, meta.to_string())
    };
    assert_eq!(
        targets,
        [
            target("a", r#"{"description":"a job"}"#),
            target("b", "null")
        ]
    );

    let dumped: BTreeMap<String, Vec<u8>> = (fs::read_dir(&dump).unwrap())
        .map(|e| {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            (name, fs::read(e.path()).unwrap())
        })
        .collect();
    assert_eq!(rebuilt, dumped);

    let names: BTreeSet<&str> = sources.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["empty", "filtered", "fixed.drv", "flat", "keep", "text"].into()
    );
    let Some(Origin::Local(filtered)) = &sources["filtered"].origin else {
        panic!("{:?}", sources["filtered"]);
    };
    assert_eq!(
        filtered.filter.as_option().unwrap().paths,
        [Bytes::from_static(b"keep")]
    );
    let nar = sources["filtered"].nar.as_option().unwrap();
    assert_eq!(nar.sha256.as_ref().unwrap().len(), 32);
    assert!(nar.size_bytes.unwrap() > 0);

    // An empty `toFile` still carries an explicit `inline_content` origin.
    assert_eq!(
        sources["empty"].origin,
        Some(Origin::InlineContent(Box::new(pb::InlineContent {
            content: Some(Bytes::new()),
            ..Default::default()
        })))
    );

    let fixed_base = store_path(sources["fixed.drv"].store_path.as_option().unwrap());
    let recipe = Origin::InlineContent(Box::new(pb::InlineContent {
        content: Some(Bytes::from(dumped[fixed_base.base_name()].clone())),
        ..Default::default()
    }));
    assert_eq!(sources["fixed.drv"].origin, Some(recipe));

    let flat = ContentAddress::Flat(Box::new(pb::Digest {
        algorithm: Some(HashAlgorithm::HASH_ALGORITHM_SHA256.into()),
        value: Some(Bytes::copy_from_slice(
            hash_bytes(HashAlgo::Sha256, b"keep").bytes(),
        )),
        ..Default::default()
    }));
    assert_eq!(sources["flat"].content_address, Some(flat));
    assert_eq!(
        sources["text"].content_address,
        Some(ContentAddress::Text(Box::new(pb::TextAddress {
            reference_handles: vec![sources["keep"].handle.unwrap()],
            ..Default::default()
        })))
    );

    // Scheduling options match for both flat env and `__structuredAttrs`.
    let opts_a = builds["a"].options.as_option().unwrap();
    assert_eq!(opts_a.allow_substitutes, Some(false));
    assert_eq!(opts_a.prefer_local_build, Some(true));
    assert!(opts_a.required_system_features.is_empty());

    let opts_b = builds["b"].options.as_option().unwrap();
    assert_eq!(opts_b.allow_substitutes, Some(false));
    assert_eq!(opts_b.prefer_local_build, Some(true));
    assert_eq!(opts_b.required_system_features, ["ca-derivations", "kvm"]);

    let opts_fixed = builds["fixed"].options.as_option().unwrap();
    assert_eq!(opts_fixed.allow_substitutes, Some(true));
    assert_eq!(opts_fixed.prefer_local_build, Some(false));
}

/// On Windows, `import` does not recognize a `.drv` file in a store directory
/// such as `C:\store`.
#[cfg(unix)]
#[rstest]
fn a_drv_file_of_an_earlier_run_gives_the_same_nodes(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let store = work.path().join("store");
    let builds = |args: &[&str]| -> Vec<pb::BuildNode> {
        let mut c = bin.cmd();
        c.env("NIX_STORE_DIR", &store)
            .args(["eval-jobs", "--impure"]);
        c.args(["--format", "proto", "--dump-drvs"]).arg(&store);
        let events = decode(&ok(c.args(args)).stdout).into_iter();
        let build = |e| match e {
            Event::Build(b) => Some(*b),
            _ => None,
        };
        events.filter_map(build).collect()
    };
    let job = r#"
      let drv = name: dep: derivation { inherit name dep; system = "x"; builder = "/bin/sh"; };
      in drv "top" (drv "dep" null)"#;
    let evaluated = builds(&["--expr", job]);
    assert_eq!(evaluated.len(), 2);
    assert!(evaluated.iter().all(|b| b.hash_derivation_modulo.is_some()));
    let top_sp = store_path(evaluated[1].drv_path.as_option().unwrap());
    let top = store.join(top_sp.base_name());
    let import = ["--argstr", "drv", top.to_str().unwrap(), "--expr"];
    let imported = builds(&[&import[..], &["{ drv }: import drv"]].concat());
    assert_eq!(imported, evaluated);
}

/// A pure evaluation must not read an unreferenced `.drv` off the host store
/// when an expression fabricates a `{ type = "derivation"; drvPath = ...; }`.
#[cfg(unix)]
#[rstest]
fn pure_eval_refuses_to_read_host_store_drv(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let store = work.path().join("store");
    let seed = ok(bin
        .cmd()
        .env("NIX_STORE_DIR", &store)
        .args(["eval-jobs", "--impure", "--format", "proto", "--dump-drvs"])
        .arg(&store)
        .args([
            "--expr",
            r#"derivation { name = "secret"; system = "x"; builder = "/bin/sh"; token = "do-not-leak"; }"#,
        ]));
    let secret_sp = decode(&seed.stdout)
        .into_iter()
        .find_map(|e| match e {
            Event::Build(b) => Some(store_path(b.drv_path.as_option().unwrap())),
            _ => None,
        })
        .unwrap();
    let secret_full = store.join(secret_sp.base_name());

    let out = ok(bin
        .cmd()
        .env("NIX_STORE_DIR", &store)
        .args([
            "eval-jobs",
            "--format",
            "proto",
            "--argstr",
            "drv",
            secret_full.to_str().unwrap(),
            "--expr",
            r#"{ drv }: { leak = { type = "derivation"; name = "secret"; system = "x"; drvPath = drv; outPath = "${drv}"; }; }"#,
        ]));
    assert!(
        !out.stdout
            .windows(b"do-not-leak".len())
            .any(|w| w == b"do-not-leak"),
        "pure evaluation leaked host store .drv contents"
    );
    let events = decode(&out.stdout);
    assert!(!events.iter().any(|e| matches!(e, Event::Build(_))));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Error(err) if err.attr_path == ["leak"]
            && err.message.as_deref().is_some_and(|m| m.contains("forbidden in pure evaluation mode"))
    )));
}

#[rstest]
fn a_fatal_walk_error_marks_tree_incomplete(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("jobs.nix"), b"{ \"\xff\" = null; }").unwrap();
    let o = bin
        .cmd()
        .current_dir(work.path())
        .args(["eval-jobs", "--format", "proto", "--impure", "jobs.nix"])
        .output()
        .unwrap();
    assert!(!o.status.success());
    let events = decode(&o.stdout);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Error(err) if err.fatal == Some(true)))
    );
    assert!(matches!(
        events.last(),
        Some(Event::Summary(s)) if s.tree_complete == Some(false) && s.error_count == Some(1)
    ));
}

/// The tracing cache keeps the JSON lines of a run, under a key that does not
/// name the format.
#[rstest]
fn a_cached_json_run_does_not_answer_for_the_stream(bin: Iets) {
    let job = r#"derivation { name = "a"; system = "x"; builder = "/bin/sh"; }"#;
    let run = |flags: &[&str]| {
        let mut c = bin.cmd();
        c.args(["eval-jobs", "--impure", "--expr", job]);
        ok(c.args(flags)).stdout
    };
    let stream = run(&["--format", "proto"]);
    run(&["--no-instantiate", "--max-memory-size", "0"]);
    assert_eq!(run(&["--format", "proto"]), stream);
}

/// There are enough jobs to fill the write buffer, so the write fails before
/// the evaluation gets to the invalid name.
#[cfg(target_os = "linux")]
#[rstest]
fn a_failed_write_does_not_hide_an_evaluation_error(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    let mut jobs = br#"builtins.listToAttrs (builtins.genList (i: {
      name = "a${toString i}";
      value = derivation { name = "a${toString i}"; system = "x"; builder = "/bin/sh"; };
    }) 1000) // { z = { recurseForDerivations = true; ""#
        .to_vec();
    jobs.extend(b"\xff\" = null; }; }");
    fs::write(work.path().join("jobs.nix"), jobs).unwrap();
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    let mut c = bin.cmd();
    c.args(["eval-jobs", "--format", "proto", "--impure", "jobs.nix"]);
    let child = c
        .current_dir(work.path())
        .stdout(full)
        .stderr(Stdio::piped());
    let o = child.spawn().unwrap().wait_with_output().unwrap();
    assert!(!o.status.success());
    for message in ["invalid UTF-8", "cannot write to stdout"] {
        assert!(stderr(&o).contains(message), "{}", stderr(&o));
    }
}

#[rstest]
#[case(&["--max-memory-size", "100"], "--max-memory-size")]
#[case(&["--apply", "x: { }"], "--apply")]
#[case(&["--constituents"], "--format proto is incompatible with: --constituents")]
fn what_the_stream_cannot_hold_is_refused(
    bin: Iets,
    #[case] flags: &[&str],
    #[case] message: &str,
) {
    let mut c = bin.cmd();
    c.args(["eval-jobs", "--format", "proto", "--expr", "{ }"]);
    let o = c.args(flags).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
    assert!(stderr(&o).contains(message), "{}", stderr(&o));
}
