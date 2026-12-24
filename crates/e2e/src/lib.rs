//! What the tests that run the `iets` binary share. The crate does not depend
//! on the library, so an edit to iets reruns these tests and compiles none.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

#[cfg(unix)]
pub mod e2e;
pub mod hermetic;

const BIN: &str = if cfg!(windows) { "iets.exe" } else { "iets" };

/// The binary under test, which cargo built with the test. Cargo builds it
/// for `--workspace`, but not for `-p iets-e2e`.
pub fn iets_bin() -> &'static Path {
    static PATH: LazyLock<PathBuf> = LazyLock::new(|| profile_dir().join(BIN));
    &PATH
}

/// The top of the repository, which has the fixtures in `tests/`.
pub fn root() -> &'static Path {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    here.ancestors().nth(2).expect("crates/e2e")
}

/// `target/debug`. How far above the test it is depends on the version of cargo.
fn profile_dir() -> PathBuf {
    let exe = env::current_exe().expect("the test's own path");
    let dir = exe.ancestors().skip(1).find(|d| d.join(BIN).is_file());
    let Some(dir) = dir else {
        panic!("no {BIN} above {}: run cargo build", exe.display());
    };
    dir.to_path_buf()
}

/// Where the test homes go.
pub(crate) fn tmp_dir() -> PathBuf {
    let dir = profile_dir().with_file_name("tmp");
    fs::create_dir_all(&dir).expect("create the temporary directory");
    dir
}
