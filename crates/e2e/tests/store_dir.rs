//! `NIX_STORE_DIR` and `NIX_STATE_DIR` move the store and the daemon socket,
//! as in Nix.

use iets_e2e::hermetic;

use hermetic::{Iets, bin, stderr, stdout};
use rstest::rstest;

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
