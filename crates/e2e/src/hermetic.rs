//! The binary under test, cut off from the machine: it gets only the
//! environment below and, from the [`bin`] fixture, a home of its own
//! per test, so a `nix.conf` or a cache from an earlier run cannot change
//! what it prints.

use crate::{iets_bin, root, tmp_dir};
use iets_sys::path_to_internal;
use rstest::fixture;
use std::env;
use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

/// The IETS_ settings every run gets. tests/e2e gives them to Nix too, so a
/// shell either one starts has the same environment.
pub const ENV: &[(&str, &str)] = &[
    // a loaded machine must not turn a completion into none
    ("IETS_COMPLETE_MS", "0"),
    ("IETS_PROGRESS", "false"),
];

/// What a process needs to start, and nothing that changes what iets does.
const INHERIT: &[&str] = &[
    "PATH",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SystemRoot",
    "SystemDrive",
    "PATHEXT",
    "ComSpec",
];

/// iets with a home of its own, kept for the whole test so runs within it
/// share a cache.
pub struct Iets {
    home: TempDir,
}

#[fixture]
pub fn bin() -> Iets {
    let tmp = tmp_dir();
    let home = TempDir::with_prefix_in("home-", tmp).expect("create the test home");
    Iets { home }
}

impl Iets {
    pub fn cmd(&self) -> Command {
        self.cmd_as(iets_bin())
    }

    /// `iets` started as `prog`, a link to it under another name.
    pub fn cmd_as(&self, prog: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(prog);
        isolate(&mut c);
        c.current_dir(root());
        let home = self.home.path();
        // its own so a test can fake HOME
        c.env("XDG_CACHE_HOME", home.join(".cache"))
            .env("HOME", home)
            .env("XDG_CONFIG_DIRS", "/nonexistent")
            .env("NIX_CONF_DIR", "/nonexistent")
            // never build on the machine's daemon
            .env("NIX_DAEMON_SOCKET_PATH", "/nonexistent")
            // the expected paths are Nix's under /nix/store, on every platform
            .env("NIX_STORE_DIR", "/nix/store");
        c
    }
}

/// Only `INHERIT` and [`ENV`]. tests/e2e starts Nix with this too.
pub fn isolate(c: &mut Command) {
    c.env_clear();
    for k in INHERIT {
        if let Some(v) = env::var_os(k) {
            c.env(k, v);
        }
    }
    c.envs(ENV.iter().copied());
}

/// Runs `c`, and panics with its stderr unless it succeeds.
pub fn ok(c: &mut Command) -> Output {
    let o = c.output().expect("spawn");
    assert!(
        o.status.success(),
        "{c:?} failed with {}:\n{}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    o
}

/// Without the trailing newline.
pub fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim_end().to_string()
}

pub fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// `p` as a Nix path expression: a path literal cannot hold the colon of a
/// drive, so this goes through the evaluator's `/C:/...` form on Windows.
pub fn nix_path(p: &Path) -> String {
    let internal = String::from_utf8(path_to_internal(p)).expect("utf-8 path");
    // `${` in a temporary directory's name is text, not interpolation
    let quoted = serde_json::to_string(&internal).expect("json escape");
    format!("(/. + {})", quoted.replace("${", "\\${"))
}
