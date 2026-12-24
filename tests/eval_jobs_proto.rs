//! `iets eval-jobs --format proto`: the stream holds what the `.drv` files do.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use iets::jobs::proto::pb::eval_event::Event;
use iets::jobs::proto::pb::source_node::Origin;
use iets::jobs::proto::pb::{self, ContentAddressMethod};
use iets::store::drv::{Derivation, DerivationOutput, InputNode};
use iets::store::hash::{Hash, HashAlgo};
use iets::store::path::{IngestionMethod, StorePath};
use iets_e2e::hermetic::{Iets, bin, ok, stderr};
use prost::Message;
use rstest::rstest;

const JOBS: &str = r#"
let
  drv = attrs: derivation ({ system = "x86_64-linux"; builder = "/bin/sh"; } // attrs);
  text = builtins.toFile "text" "names ${./src/keep}";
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
in {
  a = drv {
    name = "a";
    args = [ "-c" text ];
    outputs = [ "out" "dev" ];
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
    inherit floating;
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

fn method(m: ContentAddressMethod) -> IngestionMethod {
    match m {
        ContentAddressMethod::Flat => IngestionMethod::Flat,
        ContentAddressMethod::Nar => IngestionMethod::Recursive,
        ContentAddressMethod::Text => IngestionMethod::Text,
        ContentAddressMethod::Unspecified => panic!("no method"),
    }
}

fn output(o: &pb::Output) -> DerivationOutput {
    let path = (o.store_path.as_ref()).map(|p| StorePath::from_base_name(p).unwrap());
    let Some(ca) = &o.content_address else {
        return path.map_or(DerivationOutput::Deferred, DerivationOutput::InputAddressed);
    };
    let algo = HashAlgo::parse(&ca.hash_algorithm).unwrap();
    let method = method(ca.method());
    match &ca.digest {
        Some(digest) => DerivationOutput::Fixed {
            method,
            hash: Hash::from_bytes(algo, digest).unwrap(),
        },
        None => DerivationOutput::CaFloating { method, algo },
    }
}

fn input(s: &pb::OutputSelection) -> InputNode {
    InputNode {
        outputs: s.outputs.iter().cloned().collect(),
        children: (s.dynamic.iter())
            .map(|(o, s)| (o.clone(), input(s)))
            .collect(),
    }
}

/// The derivation of a node, whose inputs `paths` has by their handles.
fn derivation(b: &pb::BuildNode, paths: &HashMap<u32, StorePath>) -> Derivation {
    Derivation {
        name: "unused".into(),
        outputs: (b.outputs.iter())
            .map(|o| (o.name.clone(), output(o)))
            .collect(),
        input_srcs: b.input_sources.iter().map(|h| paths[h].clone()).collect(),
        input_drvs: (b.input_builds.iter())
            .map(|i| {
                let used = input(i.selection.as_ref().unwrap());
                (paths[&i.handle].clone(), used)
            })
            .collect(),
        platform: b.system.clone(),
        builder: String::from_utf8(b.builder.clone()).unwrap(),
        args: b.args.clone(),
        env: (b.env.iter())
            .map(|v| (v.name.clone(), v.value.clone()))
            .collect(),
        structured_attrs: b.structured_attrs.clone(),
    }
}

#[rstest]
fn the_stream_rebuilds_every_drv_file(bin: Iets) {
    let work = tempfile::tempdir().unwrap();
    write_jobs(work.path());
    let dump = work.path().join("drvs");
    let out = ok(bin
        .cmd()
        .current_dir(work.path())
        .args(["eval-jobs", "--format", "proto", "--impure", "--meta"])
        .arg("--provenance")
        .arg("--dump-drvs")
        .arg(&dump)
        .arg("jobs.nix"));
    let events = decode(&out.stdout);
    assert!(matches!(&events[0], Event::Header(h) if h.store_dir == "/nix/store"));
    let summary = pb::EvalSummary {
        targets: 2,
        errors: 1,
    };
    assert_eq!(events.last(), Some(&Event::Summary(summary)));

    // a lookup fails here when a node comes before one it refers to
    let mut paths = HashMap::new();
    let mut rebuilt = BTreeMap::new();
    let mut sources = BTreeMap::new();
    let mut targets = Vec::new();
    for event in events {
        match event {
            Event::Source(s) => {
                assert!(s.references.iter().all(|h| paths.contains_key(h)));
                let path = StorePath::from_base_name(&s.store_path).unwrap();
                sources.insert(path.name().to_string(), s.clone());
                assert!(paths.insert(s.handle, path).is_none());
            }
            Event::Build(b) => {
                let path = StorePath::from_base_name(&b.drv_path).unwrap();
                let mut drv = derivation(&b, &paths);
                drv.name = Derivation::name_from_path(&path).unwrap().to_string();
                rebuilt.insert(b.drv_path.clone(), drv.unparse().unwrap());
                assert!(paths.insert(b.handle, path).is_none());
            }
            Event::Target(t) => {
                let position = t.position.unwrap();
                assert!(position.contains("jobs.nix:"), "{position}");
                let name = paths[&t.handle].name().to_string();
                targets.push((t.attr_path, name, t.meta_json.unwrap()));
            }
            Event::Error(e) => {
                assert_eq!(e.attr_path, ["broken"]);
                assert!(e.message.contains("no such job"), "{}", e.message);
                assert!(!e.fatal);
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
    assert_eq!(names, ["filtered", "fixed.drv", "keep", "text"].into());
    let Some(Origin::Local(filtered)) = &sources["filtered"].origin else {
        panic!("{:?}", sources["filtered"]);
    };
    assert_eq!(filtered.filter.as_ref().unwrap().accepted, [b"keep"]);
    let recipe = Origin::Text(dumped[&sources["fixed.drv"].store_path].clone());
    assert_eq!(sources["fixed.drv"].origin, Some(recipe));
    assert_eq!(sources["text"].references, [sources["keep"].handle]);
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
