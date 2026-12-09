//! `NIX_STORE_DIR` and `NIX_STATE_DIR` move the store and the daemon socket,
//! as in Nix.

mod hermetic;

#[cfg(unix)]
use hermetic::ok;
use hermetic::{Iets, bin, stderr, stdout};
use rstest::rstest;
#[cfg(unix)]
use std::{fs, os::unix::fs::symlink, path::PathBuf, process::Command};

#[rstest]
fn store_dir_follows_nix_store_dir(bin: Iets) {
    let expr = r#"let mk = dep: derivation { name = "x"; system = "x"; builder = "/b"; inherit dep; }; in [ builtins.storeDir (mk (mk "").outPath).drvPath ]"#;
    let o = bin
        .cmd()
        .env("NIX_STORE_DIR", "/tmp/other!dir/store")
        .args(["eval", "--json", "--strict", "--expr", expr])
        .output()
        .expect("run iets");
    let out = stdout(&o);
    assert!(o.status.success(), "{}", stderr(&o));
    let v: Vec<String> = serde_json::from_str(&out).expect("json list");
    assert_eq!(v[0], "/tmp/other!dir/store");
    assert!(v[1].starts_with("/tmp/other!dir/store/"), "{out}");
}

// Windows has no daemon socket
#[cfg(unix)]
#[rstest]
fn daemon_socket_follows_nix_state_dir(bin: Iets) {
    let drv = r#"derivation { name = "x"; system = "x"; builder = "/b"; }"#;
    for args in [
        &["build", "--expr", drv][..],
        &["nix-instantiate", "--expr", drv],
    ] {
        let o = bin
            .cmd()
            .env_remove("NIX_DAEMON_SOCKET_PATH")
            .env("NIX_STATE_DIR", "/nonexistent/state")
            .args(args)
            .output()
            .expect("run iets");
        let err = stderr(&o);
        assert!(!o.status.success(), "{args:?}");
        assert!(
            err.contains("/nonexistent/state/daemon-socket/socket"),
            "{args:?}: {err}"
        );
    }
}

/// The paths go into Nix expressions as path literals, which a Windows path
/// is not.
#[cfg(unix)]
#[rstest]
fn valid_paths_file_skips_rehashing_mounted_store_paths(bin: Iets) {
    let dir = tempfile::tempdir().unwrap();
    let (store, seed) = (dir.path().join("store"), dir.path().join("seed"));
    fs::create_dir_all(&seed).unwrap();
    fs::write(seed.join("value.nix"), "1\n").unwrap();
    // no daemon (`bin` points it nowhere) and no network
    let eval = || {
        let mut c = bin.cmd();
        c.env("NIX_STORE_DIR", &store)
            .env("IETS_OFFLINE", "1")
            .arg("eval");
        c
    };
    // `seed`'s store path under `store`, holding other bytes: without a
    // daemon, iets hashes it and refuses it unless the manifest lists it
    let path = format!(
        r#"builtins.path {{ path = {}; name = "source"; }}"#,
        seed.display()
    );
    let probe = ok(eval().args(["--impure", "--no-cache", "--raw", "--expr", &path]));
    let mounted = PathBuf::from(stdout(&probe));
    assert!(mounted.starts_with(&store), "{}", mounted.display());
    fs::create_dir_all(&mounted).unwrap();
    fs::write(mounted.join("value.nix"), "42\n").unwrap();
    let sri = iets::store::nar::nar_hash(&seed).unwrap().to_sri();
    let expr = format!(
        r#"import ((builtins.fetchTree {{ type = "tarball"; url = "https://example.invalid/src.tar.gz"; narHash = "{sri}"; }}) + "/value.nix")"#
    );
    let manifest = dir.path().join("valid-paths.txt");
    fs::write(&manifest, format!("# mounted\n{}\n", mounted.display())).unwrap();
    let cache = dir.path().join("cache");
    let fails = |c: &mut Command| !c.output().unwrap().status.success();

    assert!(fails(eval().args(["--no-cache", "--expr", &expr])));
    let o =
        ok(eval()
            .env("IETS_VALID_PATHS_FILE", &manifest)
            .args(["--no-cache", "--expr", &expr]));
    assert_eq!(stdout(&o), "42");
    // the classic commands read the setting too
    let classic = dir.path().join("nix-instantiate");
    symlink(env!("CARGO_BIN_EXE_iets"), &classic).unwrap();
    let o = ok(bin
        .cmd_as(&classic)
        .env("NIX_STORE_DIR", &store)
        .env("IETS_OFFLINE", "1")
        .env("IETS_VALID_PATHS_FILE", &manifest)
        .args(["--eval", "--expr", &expr]));
    assert_eq!(stdout(&o).trim(), "42");
    // the manifest keys the tracing cache: no hit without it
    let o = ok(eval()
        .arg("--cache-dir")
        .arg(&cache)
        .arg("--valid-paths-file")
        .arg(&manifest)
        .args(["--expr", &expr]));
    assert_eq!(stdout(&o), "42");
    assert!(fails(
        eval()
            .arg("--cache-dir")
            .arg(&cache)
            .args(["--expr", &expr])
    ));
    // a listed path still has to be on disk
    fs::remove_dir_all(&mounted).unwrap();
    assert!(fails(
        eval()
            .args(["--no-cache", "--valid-paths-file"])
            .arg(&manifest)
            .args(["--expr", &expr])
    ));
    fs::write(&manifest, "/not/in/store\n").unwrap();
    let o = eval()
        .args(["--no-cache", "--valid-paths-file"])
        .arg(&manifest)
        .args(["--expr", "1"])
        .output()
        .unwrap();
    assert!(stderr(&o).contains("line 1"), "{}", stderr(&o));
}
