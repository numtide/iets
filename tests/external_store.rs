//! Integration tests for the external store and substituter helper protocol
//! (`iets-store-<scheme>`) backed by the real `examples/iets-store-mock.rs` binary.

#![cfg(not(target_os = "wasi"))]

mod hermetic;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::slice;
use std::sync::{Arc, OnceLock};
#[cfg(unix)]
use std::thread;
use std::time::{Duration, Instant};

use hermetic::{Iets, bin, ok, stderr, stdout};
use iets::build::backend::{Backend, Batch, Drv, Job, Status};
use iets::build::executor::Places;
use iets::error::Result;
use iets::fetch::http::Url;
use iets::remote::event::Event;
use iets::remote::external::{
    BuildCallbacks, Built, DEFAULT_MAX_FRAME_BYTES, ExpectedNar, ExternalBackend, ExternalClient,
    ExternalConfig, helper_binary_name,
};
use iets::remote::plan::Object;
use iets::remote::worker::Options;
use iets::settings::BuilderSpec;
use iets::store::drv::{Derivation, DerivationOutput};
use iets::store::hash::{Hash, HashAlgo, hash_bytes};
use iets::store::nar::dump_string;
use iets::store::narinfo::{Fetched, NarInfo};
use iets::store::path::{IngestionMethod, StorePath, make_fixed_output_path, make_store_path};
use iets::store::source::{SourceKind, SourceOrigin, SrcPath};
use rstest::rstest;
use tempfile::{NamedTempFile, TempDir, tempdir};

/// The mock helper, built by `cargo test` with the examples. A filtered run
/// builds it here, into this test's own target directory and profile, when
/// it is missing or older than its source.
fn mock_helper_exe() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let exe = env::current_exe().expect("current_exe");
        let profile_dir = exe
            .parent()
            .and_then(Path::parent)
            .expect("target profile dir");
        let candidate = profile_dir
            .join("examples")
            .join(helper_binary_name("mock"));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/iets-store-mock.rs");
        let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        if modified(&candidate).is_some_and(|built| modified(&source) <= Some(built)) {
            return candidate;
        }
        // not read off this test's path: cargo may name the directories it
        // builds in by a hash
        let profile = if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        };
        let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .parent()
            .expect("target dir");
        let out = Command::new(env!("CARGO"))
            .args([
                "build",
                "--example",
                "iets-store-mock",
                "--message-format=json-render-diagnostics",
                "--profile",
                profile,
            ])
            .arg("--target-dir")
            .arg(target_dir)
            .stderr(Stdio::inherit())
            .output()
            .expect("spawn cargo build --example iets-store-mock");
        assert!(
            out.status.success(),
            "cargo build --example iets-store-mock failed"
        );
        // where cargo put it, whatever the layout
        (out.stdout.split(|b| *b == b'\n'))
            .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
            .filter(|m| m["target"]["name"] == "iets-store-mock")
            .find_map(|m| m["executable"].as_str().map(PathBuf::from))
            .expect("cargo reports the built example")
    })
}

fn mock_config(url: &str) -> ExternalConfig {
    ExternalConfig {
        scheme: "mock".to_string(),
        url: url.to_string(),
        helper: mock_helper_exe().to_path_buf(),
        system: "x86_64-linux".to_string(),
    }
}

fn client(url: &str) -> ExternalClient {
    ExternalClient::open(&mock_config(url), &Options::default()).expect("open the mock helper")
}

fn backend(url: &str) -> ExternalBackend {
    ExternalBackend::open(&mock_config(url), &Options::default()).expect("open the mock helper")
}

/// `build_batch` with no progress callback.
fn build(c: &mut ExternalClient, jobs: &[Job], mut on_event: impl FnMut(Event)) -> Result<Built> {
    let mut on_progress = |_: u64, _: u64, _: u64, _: u64| {};
    let mut cb = BuildCallbacks {
        on_event: &mut on_event,
        on_progress: &mut on_progress,
    };
    c.build_batch(jobs, &Options::default(), &mut cb)
}

/// `jobs` of the derivations `drvs`, built on `backend`.
fn submit(
    backend: &mut ExternalBackend,
    drvs: &[&Drv],
    jobs: &[Job],
    on_event: &mut dyn FnMut(Event),
) -> Result<HashMap<String, Status>> {
    let all = |_: bool| {
        Ok((drvs.iter())
            .map(|d| Drv {
                path: d.path.clone(),
                aterm: d.aterm.clone(),
            })
            .collect())
    };
    backend.submit(&Batch { jobs, drvs: &all }, on_event)
}

/// A store path named `name`, with a hash derived from it.
fn store_path(name: &str) -> StorePath {
    make_store_path("test", &hash_bytes(HashAlgo::Sha256, name.as_bytes()), name).unwrap()
}

/// The derivation `name` with `outputs`, as its path and ATerm.
fn drv_with(name: &str, outputs: BTreeMap<String, DerivationOutput>) -> Drv {
    let drv = Derivation {
        name: name.to_string(),
        outputs,
        platform: "x86_64-linux".to_string(),
        builder: "/bin/sh".to_string(),
        ..Derivation::default()
    };
    let aterm = Arc::new(drv.with_aterm(|b| b.to_vec()).unwrap());
    let path = store_path(&format!("{name}.drv"));
    Drv { path, aterm }
}

/// A derivation building `name`'s `outputs`, as its path and ATerm, and its
/// outputs' paths.
fn make_drv(name: &str, outputs: &[String]) -> (Drv, BTreeMap<String, StorePath>) {
    let paths: BTreeMap<String, StorePath> = (outputs.iter())
        .map(|out| match out.as_str() {
            "out" => (out.clone(), store_path(name)),
            _ => (out.clone(), store_path(&format!("{name}-{out}"))),
        })
        .collect();
    let outputs = (paths.iter())
        .map(|(out, p)| (out.clone(), DerivationOutput::InputAddressed(p.clone())))
        .collect();
    (drv_with(name, outputs), paths)
}

/// A derivation building `name`, and its one output's path.
fn make_sample_drv(name: &str) -> (Drv, StorePath) {
    let (drv, mut paths) = make_drv(name, &["out".to_string()]);
    (drv, paths.remove("out").unwrap())
}

/// `d` as an upload, the only way a helper gets a derivation's ATerm.
fn drv_object(d: &Drv) -> Object {
    Object::drv(d.path.clone(), d.aterm.clone(), BTreeSet::new())
}

/// `path` holding `contents`, as `builtins.fetchClosure` brings a path for
/// upload: a closure object, whatever it holds.
fn closure_object(path: &StorePath, contents: &[u8]) -> Object {
    let mut nar = Vec::new();
    dump_string(contents, &mut nar).unwrap();
    let file = NamedTempFile::new().unwrap();
    fs::write(file.path(), &nar).unwrap();
    let info = NarInfo {
        path: path.clone(),
        url: String::new(),
        compression: "none".into(),
        file_size: nar.len() as u64,
        nar_hash: hash_bytes(HashAlgo::Sha256, &nar),
        nar_size: nar.len() as u64,
        references: BTreeSet::new(),
        self_ref: false,
        deriver: None,
        sigs: Vec::new(),
        ca: None,
    };
    Object::Closure {
        fetched: Arc::new(Fetched {
            store: Url::parse("mock://closure").unwrap(),
            info,
        }),
        nar: Arc::new(file.into_temp_path()),
    }
}

fn job(d: &Drv) -> Job {
    Job {
        drv: d.path.clone(),
        outputs: vec!["out".into()],
    }
}

/// The `fixed:r:sha256` path of a file holding `text`, and its NAR hash.
fn seeded(text: &str) -> (StorePath, Hash) {
    let mut nar = Vec::new();
    dump_string(text.as_bytes(), &mut nar).unwrap();
    let hash = hash_bytes(HashAlgo::Sha256, &nar);
    let sp = make_fixed_output_path(
        IngestionMethod::Recursive,
        &hash,
        "ext-closure",
        &BTreeSet::new(),
    )
    .unwrap();
    (sp, hash)
}

/// What `c` says `sp`'s NAR is, for a fetch to check against.
fn expected(c: &mut ExternalClient, sp: &StorePath) -> ExpectedNar {
    let entry = c.query_path_info(vec![sp.to_string()]).unwrap().remove(0);
    ExpectedNar {
        nar_hash: Hash::from_bytes(HashAlgo::Sha256, &entry.nar_hash).unwrap(),
        nar_size: entry.nar_size,
    }
}

/// A `PATH` that finds `iets-store-mock` first, and the directory that holds it.
fn path_with_mock() -> (TempDir, OsString) {
    let bin_dir = tempdir().unwrap();
    let link_path = bin_dir.path().join(helper_binary_name("mock"));
    #[cfg(unix)]
    symlink(mock_helper_exe(), &link_path).unwrap();
    #[cfg(not(unix))]
    fs::copy(mock_helper_exe(), &link_path).unwrap();
    let orig = env::var_os("PATH").unwrap_or_default();
    let dirs = [bin_dir.path().to_path_buf()]
        .into_iter()
        .chain(env::split_paths(&orig));
    (bin_dir, env::join_paths(dirs).unwrap())
}

/// A helper that runs the mock with `token` as its session token, whatever
/// iets gives it, so a client without that token is refused, and the
/// directory that holds it.
#[cfg(unix)]
fn mock_expecting_token(token: &str) -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    // beside the script under a fixed name, so its source quotes no path
    symlink(mock_helper_exe(), dir.path().join("mock")).unwrap();
    let path = dir.path().join(helper_binary_name("mock"));
    let script =
        format!("#!/bin/sh\nIETS_STORE_HELPER_TOKEN='{token}' exec \"${{0%/*}}/mock\" \"$@\"\n");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    (dir, path)
}

/// A new directory under `root` whose path is `len` bytes long, or one more.
#[cfg(target_os = "linux")]
fn deep_dir(root: &Path, len: usize) -> PathBuf {
    let mut dir = fs::canonicalize(root).unwrap();
    while dir.as_os_str().len() < len {
        let left = len - dir.as_os_str().len();
        dir.push("d".repeat(left.saturating_sub(1).clamp(1, 200)));
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Fails unless process `pid` is gone within 2 s.
#[cfg(unix)]
fn assert_reaped(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    // SAFETY: signal 0 only checks that the process exists.
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        assert!(Instant::now() < deadline, "helper pid {pid} was not reaped");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn handshake_and_protocol_version_mismatch_fails_closed() {
    let mut c = client("mock://ok");
    let name = format!("iets-store-mock{}", env::consts::EXE_SUFFIX);
    assert_eq!(c.info().helper_name, name);
    assert_eq!(c.info().helper_version, "0.1.0");
    assert!(c.info().trusted);
    c.shutdown();

    let err = ExternalClient::open(
        &mock_config("mock://bad?bad_version=99"),
        &Options::default(),
    )
    .err()
    .expect("protocol version mismatch must fail closed");
    assert!(
        err.to_string().contains("protocol version 99"),
        "unexpected error: {err}"
    );
}

#[test]
fn query_missing_and_query_path_info_batching() {
    let seed = store_path("seeded-pkg");
    let missing = store_path("absent-pkg");
    let mut c = client(&format!("mock://q?seed_path={seed}&seed_text=hello-seed"));
    let both = || vec![seed.to_string(), missing.to_string()];

    let res = c.query_missing(both(), false).unwrap();
    assert_eq!(res.valid_paths, vec![seed.to_string()]);
    assert_eq!(res.missing_paths, vec![missing.to_string()]);

    let infos = c.query_path_info(both()).unwrap();
    assert_eq!(infos.len(), 2);
    assert!(infos[0].found);
    assert_eq!(infos[0].nar_hash.len(), 32);
    assert!(infos[0].nar_size > 0);
    assert!(!infos[1].found);

    // With substitute=true, the helper realizes missing paths into valid_paths.
    let sub = c.query_missing(both(), true).unwrap();
    assert_eq!(sub.valid_paths, both());
    assert!(sub.missing_paths.is_empty());
}

#[test]
fn upload_build_batch_fetch_and_build_log_roundtrip() {
    let tmp = tempdir().unwrap();
    let src_file = tmp.path().join("src.txt");
    fs::write(&src_file, b"source-payload").unwrap();
    let src_obj = Object::source(
        store_path("src-txt"),
        SourceOrigin {
            at: SrcPath::fs(&src_file, None),
            kind: SourceKind::Source,
            nar: None,
        },
    )
    .unwrap();

    let (ok_drv, ok_out) = make_sample_drv("good-pkg");
    let (fail_drv, _) = make_sample_drv("fail-pkg");
    let (ok_drv_obj, fail_drv_obj) = (drv_object(&ok_drv), drv_object(&fail_drv));

    // Exercise local-path handoff + inline .drv + streamed build events.
    let mut backend = backend("mock://build?fail_drv=fail-pkg&echo_uri=1");
    let uploaded = backend
        .add_objects(&[&src_obj, &ok_drv_obj, &fail_drv_obj], &mut |_| {})
        .unwrap();
    assert!(uploaded > 0);

    // Also verify streamed source upload path when LOCAL_PATH_HANDOFF is disabled.
    let streamed_bytes = self::backend("mock://stream?no_handoff=1")
        .add_objects(&[&src_obj], &mut |_| {})
        .unwrap();
    assert!(streamed_bytes > 0);

    let jobs = [job(&ok_drv), job(&fail_drv)];
    let mut events = Vec::new();
    let statuses = submit(&mut backend, &[&ok_drv, &fail_drv], &jobs, &mut |e| {
        events.push(e)
    })
    .unwrap();
    let (ok_path, fail_path) = (ok_drv.path.to_string(), fail_drv.path.to_string());

    assert!(statuses[&ok_path].ok);
    assert!(!statuses[&fail_path].ok);
    assert_eq!(statuses[&fail_path].exit, 1);
    // the helper's reason repeats its URI, which iets passes on redacted
    let reason = &statuses[&fail_path].reason;
    assert!(
        reason.contains("'mock://build'") && !reason.contains("fail_drv"),
        "{reason}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Started(s) if s.drv_path == ok_path))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Phase(p) if p.phase == "buildPhase"))
    );
    assert!(events.iter().any(
        |e| matches!(e, Event::Log(l) if String::from_utf8_lossy(&l.line).contains("mock building"))
    ));
    // and so does its log line
    let logs: Vec<_> = (events.iter())
        .filter_map(|e| match e {
            Event::Log(l) => Some(String::from_utf8_lossy(&l.line)),
            _ => None,
        })
        .collect();
    assert!(
        logs.iter().any(|l| l.contains("'mock://build'"))
            && logs.iter().all(|l| !l.contains("fail_drv")),
        "{logs:?}"
    );
    assert!(
        events.iter().any(
            |e| matches!(e, Event::Failed(f) if f.drv_path == fail_path && f.reason == *reason)
        )
    );

    let outs = backend.outputs(&ok_path, &mut |_| {}).unwrap();
    assert_eq!(outs.get("out"), Some(&Some(ok_out.to_string())));

    // Fetch via streamed NAR into a directory.
    let fetch_dir = tempdir().unwrap();
    backend
        .fetch(&ok_out.to_string(), fetch_dir.path())
        .unwrap();
    let restored = fs::read_to_string(fetch_dir.path().join(ok_out.base_name())).unwrap();
    assert!(restored.contains(&ok_path), "{restored}");

    // Fetch via materialized handoff.
    let mat_dir = tempdir().unwrap();
    self::backend(&format!(
        "mock://mat?materialized=1&seed_path={ok_out}&seed_text=mat-ok"
    ))
    .fetch(&ok_out.to_string(), mat_dir.path())
    .unwrap();
    let mat_content = fs::read_to_string(mat_dir.path().join(ok_out.base_name())).unwrap();
    assert_eq!(mat_content, "mat-ok");

    // Build logs: present for built derivation and output, absent for unknown path.
    let mut log_bytes = Vec::new();
    let found = backend
        .build_log(&ok_path, &mut |chunk| {
            log_bytes.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
    assert!(found);
    let log_text = String::from_utf8(log_bytes).unwrap();
    assert!(
        log_text.contains("log-start") && log_text.contains("log-end"),
        "{log_text}"
    );

    // the failed build's log repeats the URI, which iets redacts in it too,
    // though the helper's chunks split it
    let mut fail_log = Vec::new();
    let found = backend
        .build_log(&fail_path, &mut |chunk| {
            fail_log.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
    assert!(found);
    let fail_log = String::from_utf8(fail_log).unwrap();
    assert!(
        fail_log.contains("'mock://build'") && !fail_log.contains("fail_drv"),
        "{fail_log}"
    );

    let absent = backend
        .build_log(
            "/nix/store/00000000000000000000000000000000-none.drv",
            &mut |_| Ok(()),
        )
        .unwrap();
    assert!(!absent);
}

/// An oversized reply is rejected by tonic's `max_decoding_message_size`.
#[test]
fn oversized_frames_are_rejected() {
    let mut c = client("mock://over?max_frame=8192&oversized=1");
    assert_eq!(c.info().max_frame_bytes, 8192);
    let err = c
        .query_missing(vec![store_path("x").to_string()], false)
        .unwrap_err();
    assert!(
        err.to_string().contains("OutOfRange")
            || err.to_string().contains("too large")
            || err.to_string().contains("exceeds"),
        "expected tonic oversized-message error, got: {err}"
    );
}

/// A helper's `max_frame_bytes` of 0 keeps the client's offer, which the
/// helper holds to as well, and a nonzero one below 4 KiB fails the handshake.
#[test]
fn a_zero_message_size_keeps_the_offer() {
    let mut c = client("mock://zero?max_frame=0");
    assert_eq!(c.info().max_frame_bytes, DEFAULT_MAX_FRAME_BYTES);
    let (d, _) = make_sample_drv("zero-pkg");
    c.upload_objects(&[&drv_object(&d)]).unwrap();
    let built = build(&mut c, &[job(&d)], |_| {}).unwrap();
    assert!(built.statuses[&d.path.to_string()].ok);

    let err = ExternalClient::open(
        &mock_config("mock://tiny?max_frame=4095"),
        &Options::default(),
    )
    .err()
    .expect("a message size below 4 KiB fails the handshake");
    assert!(err.to_string().contains("below minimum"), "{err}");
}

/// At the smallest message size, path infos and NARs of more paths than one
/// request can name come in as many requests as they need, each path's NAR
/// landing under its own name.
#[test]
fn queries_and_fetches_larger_than_one_message() {
    let paths: Vec<StorePath> = (0..100)
        .map(|i| store_path(&format!("many-{i:03}")))
        .collect();
    let names: Vec<String> = paths.iter().map(StorePath::to_string).collect();
    assert!(names.concat().len() > 4096);
    let mut c = client("mock://many?max_frame=4096");
    let substituted = c.query_missing(names.clone(), true).unwrap();
    assert_eq!(substituted.valid_paths, names);
    let infos = c.query_path_info(names.clone()).unwrap();
    let got: Vec<&str> = (infos.iter().filter(|e| e.found))
        .map(|e| e.store_path.as_str())
        .collect();
    assert_eq!(got, names);
    let want: Vec<ExpectedNar> = (infos.iter())
        .map(|e| ExpectedNar {
            nar_hash: Hash::from_bytes(HashAlgo::Sha256, &e.nar_hash).unwrap(),
            nar_size: e.nar_size,
        })
        .collect();
    let dir = tempdir().unwrap();
    c.fetch_outputs_into_dir(&paths, dir.path(), &want).unwrap();
    for p in &paths {
        let text = fs::read_to_string(dir.path().join(p.base_name())).unwrap();
        assert_eq!(text, format!("substituted:{p}"));
    }
}

/// A batch no one message could carry, at the smallest message size a helper
/// may negotiate, still builds: its derivations travel by `UploadObjects`, and
/// its targets in as many messages as they need, one target's outputs too.
#[test]
fn a_batch_larger_than_one_message_builds() {
    let names: Vec<String> = (0..300).map(|i| format!("output-{i:03}-of-many")).collect();
    let (wide, wide_outs) = make_drv("wide-pkg", &names);
    let (small, small_outs): (Vec<Drv>, Vec<StorePath>) = (0..100)
        .map(|i| make_sample_drv(&format!("small-pkg-{i}")))
        .unzip();
    let all: Vec<&Drv> = small.iter().chain([&wide]).collect();
    let objects: Vec<Object> = all.iter().copied().map(drv_object).collect();
    assert!(wide.aterm.len() > 4096 && names.concat().len() > 4096);

    let mut backend = backend("mock://small?max_frame=4096");
    backend
        .add_objects(&objects.iter().collect::<Vec<_>>(), &mut |_| {})
        .unwrap();
    let jobs: Vec<Job> = (small.iter().map(job))
        .chain([Job {
            drv: wide.path.clone(),
            outputs: names.clone(),
        }])
        .collect();
    let statuses = submit(&mut backend, &all, &jobs, &mut |_| {}).unwrap();
    assert_eq!(statuses.len(), jobs.len());
    assert!(statuses.values().all(|s| s.ok));
    let outs = backend
        .outputs(&wide.path.to_string(), &mut |_| {})
        .unwrap();
    let want: BTreeMap<String, Option<String>> = (wide_outs.iter())
        .map(|(out, p)| (out.clone(), Some(p.to_string())))
        .collect();
    assert_eq!(outs, want);
    // the helper built every output of every message, and says so in
    // queries of as many messages as their paths need
    let built: Vec<&StorePath> = small_outs.iter().chain(wide_outs.values()).collect();
    let valid = backend.query_valid(&built, &mut |_| {}).unwrap();
    assert_eq!(valid.len(), built.len());
}

/// Of a floating content-addressed derivation, the outputs its job did not
/// ask for have no path yet: unknown, not an error.
#[test]
fn unrequested_floating_outputs_are_unknown() {
    let floating = DerivationOutput::CaFloating {
        method: IngestionMethod::Recursive,
        algo: HashAlgo::Sha256,
    };
    let d = drv_with(
        "ca-pkg",
        ["out", "dev"]
            .map(|out| (out.to_string(), floating.clone()))
            .into(),
    );
    let mut backend = backend("mock://ca");
    backend
        .add_objects(&[&drv_object(&d)], &mut |_| {})
        .unwrap();
    let drv = d.path.to_string();
    let statuses = submit(&mut backend, &[&d], &[job(&d)], &mut |_| {}).unwrap();
    assert!(statuses[&drv].ok);
    let outs = backend.outputs(&drv, &mut |_| {}).unwrap();
    assert!(matches!(outs.get("out"), Some(Some(_))), "{outs:?}");
    assert_eq!(outs.get("dev"), Some(&None));
}

/// A derivation the helper holds as a closure object, as a fetched closure
/// brings one, builds as an uploaded `.drv` does, and a closure object at a
/// `.drv` path that is no derivation fails to.
#[test]
fn a_derivation_uploaded_as_a_closure_object_builds() {
    let (d, out) = make_sample_drv("closure-pkg");
    let junk = store_path("junk.drv");
    let mut c = client("mock://closure");
    c.upload_objects(&[
        &closure_object(&d.path, &d.aterm),
        &closure_object(&junk, b"not a derivation"),
    ])
    .unwrap();
    let junk_job = Job {
        drv: junk.clone(),
        outputs: vec!["out".into()],
    };
    let built = build(&mut c, &[job(&d), junk_job], |_| {}).unwrap();
    let drv = d.path.to_string();
    assert!(built.statuses[&drv].ok);
    assert_eq!(built.outputs[&drv]["out"], out.to_string());
    assert!(!built.statuses[&junk.to_string()].ok);
}

/// A status for a derivation the batch did not ask for fails it, though
/// every target built: that failure is not one of theirs.
#[test]
fn a_status_not_asked_for_fails_the_batch() {
    let (d, _) = make_sample_drv("stray-pkg");
    let mut c = client("mock://stray?stray_status=1");
    c.upload_objects(&[&drv_object(&d)]).unwrap();
    let err = build(&mut c, &[job(&d)], |_| {})
        .err()
        .expect("a status not asked for fails the batch");
    assert!(err.to_string().contains("did not ask for"), "{err}");
}

/// At the smallest message size, a derivation whose header leaves no room
/// for its ATerm streams it, and one whose references alone overflow a
/// message is refused before any of the upload is sent.
#[test]
fn upload_headers_fit_the_message_size() {
    let refs = |n: usize| -> BTreeSet<StorePath> {
        (0..n).map(|i| store_path(&format!("ref-{i:03}"))).collect()
    };
    let names: Vec<String> = (0..16).map(|i| format!("out{i:02}")).collect();
    let (d, _) = make_drv("many-refs", &names);
    // ~3 KiB of references and ~1.3 KiB of ATerm: either fits 4 KiB, not
    // both. Windows's own store directory makes both longer, and still so.
    if !cfg!(windows) {
        assert!((1100..1500).contains(&d.aterm.len()), "{}", d.aterm.len());
    }
    let mut c = client("mock://refs?max_frame=4096");
    c.upload_objects(&[&Object::drv(d.path.clone(), d.aterm.clone(), refs(55))])
        .unwrap();
    let info = c
        .query_path_info(vec![d.path.to_string()])
        .unwrap()
        .remove(0);
    assert!(info.found);
    assert_eq!(info.references.len(), 55);

    let (big, _) = make_sample_drv("too-many-refs");
    let err = c
        .upload_objects(&[&Object::drv(big.path.clone(), big.aterm.clone(), refs(100))])
        .unwrap_err();
    assert!(err.to_string().contains("message size"), "{err}");
    let res = c.query_missing(vec![big.path.to_string()], false).unwrap();
    assert!(res.valid_paths.is_empty());
}

/// At the smallest message size, a source whose local path would overflow
/// its header streams its NAR instead.
#[cfg(target_os = "linux")]
#[test]
fn a_local_path_too_long_for_its_header_streams() {
    let tmp = tempdir().unwrap();
    let file = deep_dir(tmp.path(), 4000).join("src.txt");
    fs::write(&file, b"source-payload").unwrap();
    let mut nar = Vec::new();
    dump_string(b"source-payload", &mut nar).unwrap();
    let hash = hash_bytes(HashAlgo::Sha256, &nar);
    let sp = store_path("long-local");
    let obj = Object::source(
        sp.clone(),
        SourceOrigin {
            at: SrcPath::fs(&file, None),
            kind: SourceKind::Source,
            nar: Some((hash, nar.len() as u64)),
        },
    )
    .unwrap();
    let mut c = client("mock://long?max_frame=4096");
    c.upload_objects(&[&obj]).unwrap();
    let info = c.query_path_info(vec![sp.to_string()]).unwrap().remove(0);
    assert!(info.found && info.nar_hash == hash.bytes());
}

/// The helper checks an upload's NAR size as well as its hash.
#[test]
fn an_upload_of_the_wrong_size_is_refused() {
    let tmp = tempdir().unwrap();
    let file = tmp.path().join("src.txt");
    fs::write(&file, b"source-payload").unwrap();
    let mut nar = Vec::new();
    dump_string(b"source-payload", &mut nar).unwrap();
    let hash = hash_bytes(HashAlgo::Sha256, &nar);
    let obj = Object::source(
        store_path("bad-size"),
        SourceOrigin {
            at: SrcPath::fs(&file, None),
            kind: SourceKind::Source,
            nar: Some((hash, nar.len() as u64 + 1)),
        },
    )
    .unwrap();
    // handed off by path, so only the helper sees the bytes
    let err = client("mock://size").upload_objects(&[&obj]).unwrap_err();
    assert!(err.to_string().contains("NAR hash and size"), "{err}");
}

/// A helper that crashes mid-stream surfaces its stderr in the error.
#[test]
fn a_helper_crash_reports_its_stderr() {
    let (d, _) = make_sample_drv("crash-pkg");
    let mut c = client("mock://crash?crash_on_build=1");
    let err = build(&mut c, &[job(&d)], |_| {})
        .err()
        .expect("a crashed helper fails the build");
    let msg = err.to_string();
    assert!(
        msg.contains("simulated fatal crash"),
        "expected helper stderr diagnostic in error: {msg}"
    );
}

/// Cancelling drops the gRPC stream (HTTP/2 `RST_STREAM`) once Started
/// arrives, and dropping the client reaps the helper.
#[test]
fn cancellation_drops_the_build_stream() {
    let (d, _) = make_sample_drv("crash-pkg");
    let mut c = client("mock://cancel?slow_cancel=1");
    c.upload_objects(&[&drv_object(&d)]).unwrap();
    let cancel = c.cancel_handle();
    let pid = c.pid();
    let err = build(&mut c, &[job(&d)], |ev| {
        if matches!(ev, Event::Started(_)) {
            cancel.cancel();
        }
    })
    .err()
    .expect("a cancelled build fails");
    assert!(
        err.to_string().contains("cancelled"),
        "expected cancellation error: {err}"
    );
    drop(c);
    #[cfg(unix)]
    assert_reaped(pid);
    #[cfg(not(unix))]
    let _ = pid;
}

/// A helper that ignores Shutdown and hangs is still reaped, promptly.
#[test]
fn a_hanging_shutdown_is_bounded() {
    let mut c = client("mock://hang?hang_shutdown=1");
    let pid = c.pid();
    let t0 = Instant::now();
    c.shutdown();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "shutdown hung waiting on unresponsive helper"
    );
    drop(c);
    #[cfg(unix)]
    assert_reaped(pid);
    #[cfg(not(unix))]
    let _ = pid;
}

/// A session token is sent with every RPC and the helper checks it: the right
/// token works for Hello and the calls after it, and a missing or wrong one
/// is refused as `Unauthenticated`.
#[test]
fn the_helper_token_is_sent_and_checked() {
    let token = "s3cret";
    let mut c = ExternalClient::open_with_token(
        &mock_config("mock://tok"),
        &Options::default(),
        token.into(),
    )
    .expect("the right token is accepted");
    c.query_missing(vec![store_path("x").to_string()], false)
        .expect("every RPC carries the token");
    drop(c);

    #[cfg(unix)]
    {
        let (_dir, helper) = mock_expecting_token(token);
        let cfg = ExternalConfig {
            helper,
            ..mock_config("mock://tok")
        };
        let missing = ExternalClient::open(&cfg, &Options::default());
        let wrong = ExternalClient::open_with_token(&cfg, &Options::default(), "wrong".into());
        for opened in [missing, wrong] {
            let err = opened
                .err()
                .expect("a helper refuses a client without its token");
            assert!(err.to_string().contains("Unauthenticated"), "{err}");
        }
    }
}

#[test]
fn scheme_validation_and_missing_helper_diagnostics() {
    for bad in [
        "../evil://host",
        "BAD://host",
        "0num://host",
        "foo/bar://host",
        "foo_bar://host",
    ] {
        let err = Places::parse(&[BuilderSpec::bare(bad)], "x86_64-linux")
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid store scheme"), "{bad}: {err}");
    }

    let err = Places::parse(
        &[BuilderSpec::bare("nonexistenthelper://host")],
        "x86_64-linux",
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("iets-store-nonexistenthelper"),
        "expected actionable helper binary name in error: {err}"
    );
}

/// `iets build --builder mock://cli` finds `iets-store-mock` in `PATH`.
#[rstest]
fn cli_build_finds_the_helper_in_path(bin: Iets) {
    let (_dir, path) = path_with_mock();
    let expr = r#"derivation { name = "mock-hello"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo hi > $out" ]; }"#;
    let out = ok(bin.cmd().env("PATH", &path).args([
        "build",
        "--builder",
        "mock://cli",
        "--no-tracing-cache",
        "-E",
        expr,
    ]));
    let built = stdout(&out);
    assert!(
        built.contains("mock-hello"),
        "expected built store path on stdout, got: {built}"
    );
}

/// `builtins.fetchClosure` against a `mock://` external substituter.
/// The `iets` it runs keeps its store in `/nix/store` (`hermetic`), and on
/// Windows this process's own store directory gives the seed another hash.
#[cfg(unix)]
#[rstest]
fn cli_fetch_closure_from_an_external_substituter(bin: Iets) {
    let (_dir, path) = path_with_mock();
    let seed_text = "from-external-substituter";
    let (seed_sp, _) = seeded(seed_text);
    let sub_url = format!("mock://sub?seed_path={seed_sp}&seed_text={seed_text}");
    let expr =
        format!(r#"builtins.fetchClosure {{ fromStore = "{sub_url}"; fromPath = {seed_sp}; }}"#);
    let out =
        ok(bin
            .cmd()
            .env("PATH", &path)
            .args(["eval", "--raw", "--no-tracing-cache", "-E", &expr]));
    assert_eq!(stdout(&out), seed_sp.to_string());
}

/// A helper URI with more than a scheme and host, here a query, may hold
/// credentials, so the run that fetched from it is not cached, and trace/
/// never keeps the URI.
/// The `iets` it runs keeps its store in `/nix/store` (`hermetic`), and on
/// Windows this process's own store directory gives the seed another hash.
#[cfg(unix)]
#[rstest]
fn a_credential_bearing_helper_uri_is_not_cached(bin: Iets) {
    let (_dir, path) = path_with_mock();
    let seed_text = "from-external-substituter";
    let (seed_sp, _) = seeded(seed_text);
    let sub_url = format!("mock://sub?seed_path={seed_sp}&seed_text={seed_text}");
    let expr =
        format!(r#"builtins.fetchClosure {{ fromStore = "{sub_url}"; fromPath = {seed_sp}; }}"#);
    let out = ok(bin
        .cmd()
        .env("PATH", &path)
        .args(["eval", "--raw", "--timings", "-E", &expr]));
    assert_eq!(stdout(&out), seed_sp.to_string());
    let err = stderr(&out);
    assert!(
        err.contains("cache: not written (uncacheable run)"),
        "{err}"
    );
}

/// `QueryPathInfo` reports the NAR hash, and a streamed fetch restores it.
#[test]
fn query_path_info_hash_and_streamed_fetch_into_dir() {
    let seed_text = "from-external-substituter";
    let (seed_sp, nar_hash) = seeded(seed_text);
    let mut c = client(&format!(
        "mock://sub?seed_path={seed_sp}&seed_text={seed_text}"
    ));
    let want = expected(&mut c, &seed_sp);
    assert_eq!(want.nar_hash, nar_hash);
    let dir = tempdir().unwrap();
    c.fetch_outputs_into_dir(
        slice::from_ref(&seed_sp),
        dir.path(),
        slice::from_ref(&want),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join(seed_sp.base_name())).unwrap(),
        seed_text
    );
}

/// A materialized path outside the staging directory fails closed.
#[test]
fn a_materialized_escape_fails_closed() {
    let seed_text = "from-external-substituter";
    let (seed_sp, _) = seeded(seed_text);
    let mut c = client(&format!(
        "mock://esc?escape_materialized=1&seed_path={seed_sp}&seed_text={seed_text}"
    ));
    let want = expected(&mut c, &seed_sp);
    let dir = tempdir().unwrap();
    let err = c
        .fetch_outputs_into_dir(
            slice::from_ref(&seed_sp),
            dir.path(),
            slice::from_ref(&want),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("escapes staging directory"),
        "expected staging escape error, got: {err}"
    );
}

/// A directory whose path is not UTF-8, so no helper could be told it,
/// gets its paths streamed instead of materialized.
#[cfg(target_os = "linux")]
#[test]
fn a_fetch_into_a_non_utf8_directory_streams() {
    let seed_text = "from-external-substituter";
    let (seed_sp, _) = seeded(seed_text);
    let mut c = client(&format!(
        "mock://mat?materialized=1&seed_path={seed_sp}&seed_text={seed_text}"
    ));
    let want = expected(&mut c, &seed_sp);
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join(OsStr::from_bytes(b"\xff-out"));
    fs::create_dir(&dir).unwrap();
    c.fetch_outputs_into_dir(slice::from_ref(&seed_sp), &dir, slice::from_ref(&want))
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.join(seed_sp.base_name())).unwrap(),
        seed_text
    );
}

/// At the smallest message size, a staging directory too long to share a
/// request with a path leaves that path's NAR streamed.
#[cfg(target_os = "linux")]
#[test]
fn a_staging_directory_too_long_for_a_request_streams() {
    let seed_text = "from-external-substituter";
    let (seed_sp, _) = seeded(seed_text);
    let mut c = client(&format!(
        "mock://long?max_frame=4096&materialized=1&seed_path={seed_sp}&seed_text={seed_text}"
    ));
    let want = expected(&mut c, &seed_sp);
    let tmp = tempdir().unwrap();
    // with the staging directory in it and the path, a request overflows
    // 4 KiB, while the fetched path stays within `PATH_MAX`
    let dir = deep_dir(tmp.path(), 4080 - seed_sp.to_string().len());
    c.fetch_outputs_into_dir(slice::from_ref(&seed_sp), &dir, slice::from_ref(&want))
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.join(seed_sp.base_name())).unwrap(),
        seed_text
    );
}

/// A fetch the helper does not end with `FetchDone(ok=true)` fails and leaves
/// the destination as it was, though the NAR itself arrived intact.
#[rstest]
#[case::streamed("")]
#[case::materialized("&materialized=1")]
fn a_failed_fetch_leaves_the_destination(#[case] how: &str) {
    let seed_text = "from-external-substituter";
    let (seed_sp, _) = seeded(seed_text);
    let mut c = client(&format!(
        "mock://notok?fetch_not_ok=1{how}&seed_path={seed_sp}&seed_text={seed_text}"
    ));
    let want = expected(&mut c, &seed_sp);
    let dir = tempdir().unwrap();
    let target = dir.path().join(seed_sp.base_name());
    fs::write(&target, "old").unwrap();
    let err = c
        .fetch_outputs_into_dir(
            slice::from_ref(&seed_sp),
            dir.path(),
            slice::from_ref(&want),
        )
        .unwrap_err();
    assert!(err.to_string().contains("incomplete"), "{err}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// A chunk for a path before its turn fails closed.
#[test]
fn an_out_of_order_fetch_fails_closed() {
    let seed_text = "from-external-substituter";
    let (seed_sp, _) = seeded(seed_text);
    let mut c = client(&format!(
        "mock://badorder?interleaved_fetch=1&seed_path={seed_sp}&seed_text={seed_text}"
    ));
    let want = expected(&mut c, &seed_sp);
    // of two paths, the mock sends the second one first
    let paths = [seed_sp.clone(), seed_sp];
    let err = c
        .fetch_outputs_to_nar(&paths, &[want.clone(), want], &mut |_, _| Ok(()))
        .unwrap_err();
    assert!(
        err.to_string().contains("out-of-order fetch"),
        "expected out-of-order fetch error, got: {err}"
    );
}
