//! What differs between operating systems, behind one interface. Callers
//! never test the platform. The Linux backend uses the kernel's own
//! facilities. The portable one gives the same answers more slowly. WASI has
//! one process, one thread, no permissions and no signals, so its backends
//! answer as that one process would.

#[cfg(target_os = "linux")]
use rustix::fs::{CWD, readlinkat, readlinkat_raw};
#[cfg(not(windows))]
use rustix::fs::{FileType, fstat};
#[cfg(target_os = "linux")]
use rustix::io::Errno;
use std::env;
use std::ffi::OsStr;
use std::fs::{metadata, read_link, symlink_metadata};
#[cfg(not(windows))]
use std::io::stderr;
use std::io::{
    self,
    ErrorKind::{NotADirectory, NotFound},
};
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
#[cfg(any(test, feature = "testkit"))]
use std::path::Path;
use std::path::PathBuf;
use std::process::exit;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(not(target_os = "linux"), path = "portable.rs")]
mod imp;

/// What to do about a fault that belongs to this process.
pub struct Fault {
    pub message: &'static [u8],
    /// Abort for a core dump, or exit with status 1.
    pub abort: bool,
}

pub mod bytescan;
pub mod context;
#[cfg_attr(windows, path = "errno_windows.rs")]
pub mod errno;
pub mod events;
#[cfg_attr(windows, path = "fault_windows.rs")]
#[cfg_attr(target_os = "wasi", path = "fault_wasi.rs")]
pub mod fault;
#[cfg_attr(windows, path = "ffi_windows.rs")]
mod ffi;
#[cfg_attr(windows, path = "fs_windows.rs")]
#[cfg_attr(target_os = "wasi", path = "fs_wasi.rs")]
pub mod fs;
pub mod fx;
pub mod heap;
pub mod json_float;
pub mod json_string;
#[cfg_attr(any(windows, target_os = "wasi"), path = "net_none.rs")]
pub mod net;
#[cfg_attr(windows, path = "process_windows.rs")]
#[cfg_attr(target_os = "wasi", path = "process_wasi.rs")]
pub mod process;
pub mod tmp;
#[cfg_attr(windows, path = "tty_windows.rs")]
#[cfg_attr(target_os = "wasi", path = "tty_wasi.rs")]
pub mod tty;
#[cfg_attr(windows, path = "vm_windows.rs")]
#[cfg_attr(target_os = "wasi", path = "vm_wasi.rs")]
pub mod vm;
pub mod winpath;

pub use ffi::native_path;
pub use ffi::{
    OsStrExt, OsStringExt, anchor_len, from_native, path_from_internal, path_to_internal,
};
#[cfg(windows)]
pub use fs::stderr_file_id;

/// Keep the drive or UNC share at the root when following an absolute path.
pub fn append_anchor<'a>(
    parts: &mut (impl Iterator<Item = &'a [u8]> + Clone),
    result: &mut Vec<u8>,
) {
    if cfg!(windows) {
        let prefix: Vec<&[u8]> = parts.clone().take(3).collect();
        for component in parts.take(anchor_len(&prefix)) {
            result.push(b'/');
            result.extend_from_slice(component);
        }
    }
}

/// The identity a regular file bound to process stderr has in the read set.
#[cfg(not(windows))]
pub fn stderr_file_id() -> Option<(u64, u64)> {
    let stat = fstat(stderr()).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return None;
    }
    #[cfg(target_vendor = "apple")]
    let dev = stat.st_dev as u64;
    #[cfg(not(target_vendor = "apple"))]
    let dev = stat.st_dev;
    Some((dev, stat.st_ino))
}

pub use imp::{
    advise_huge, beneath, discard, futex_wait, futex_wake, note_allocator_arena, start_writeback,
    without_symlinks,
};
pub use vm::resident;

/// `p` in the internal form, for a test to put into an expression.
#[cfg(any(test, feature = "testkit"))]
pub fn internal_string(p: &Path) -> String {
    String::from_utf8(path_to_internal(p)).expect("utf-8 path")
}

/// The target of a link, or `None` for a missing entry or a non-link.
pub fn link_target(path: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let at = native_path(path);
    #[cfg(target_os = "linux")]
    // Rustix allocates to convert longer input paths to C strings.
    if path.len() < 256 && !path.contains(&0) {
        let mut buf = [MaybeUninit::uninit(); 256];
        return match readlinkat_raw(CWD, at.as_ref(), &mut buf) {
            Ok((target, [])) => readlinkat(CWD, at.as_ref(), Vec::with_capacity(target.len() * 2))
                .map(|t| Some(t.into_bytes()))
                .map_err(Into::into),
            Ok((target, _)) => Ok(Some(target.to_vec())),
            Err(Errno::INVAL | Errno::NOENT | Errno::NOTDIR) => Ok(None),
            Err(e) => Err(e.into()),
        };
    }
    match symlink_metadata(&at) {
        Ok(m) if m.is_symlink() => read_link(&at).map(|p| Some(path_to_internal(&p))),
        Ok(_) => Ok(None),
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The temporary directory, resolved. Windows hands out the short `RUNNER~1`
/// form, which a resolved path never matches.
pub fn temp_dir() -> PathBuf {
    let t = env::temp_dir();
    fs::canonicalize(&t).unwrap_or(t)
}

/// `name` as a program to spawn: the caller's `PATH` decides, and the
/// directories the package bakes into `IETS_FALLBACK_PATH` (nix/iets.nix)
/// serve a caller with none, such as a systemd service. A wrapper that set
/// `PATH` instead would hand them to every child, the shell of `nix-shell`
/// included.
pub fn program(name: &OsStr) -> PathBuf {
    let find = |dirs: &OsStr| {
        env::split_paths(dirs)
            .map(|d| d.join(name))
            .find(|p| metadata(p).is_ok_and(|m| m.is_file() && fs::is_runnable(&m)))
    };
    let on_path = env::var_os("PATH").is_some_and(|p| find(&p).is_some());
    let fallback = || option_env!("IETS_FALLBACK_PATH").and_then(|d| find(OsStr::new(d)));
    match (on_path, fallback()) {
        (false, Some(p)) => p,
        _ => PathBuf::from(name),
    }
}

/// Fills `buf` from the system's random source. A failure leaves zeros: the
/// bytes are a cache key or a name suffix, and nothing here can act on it.
pub fn random(buf: &mut [u8]) {
    let _ = getrandom::fill(buf);
}

/// The time since `t0`, for timings and statistics. Zero in a fuzzing build:
/// libFuzzer records the values the code compares, and a clock reading in
/// them makes two runs with one seed keep different inputs.
pub fn elapsed(t0: Instant) -> Duration {
    if cfg!(fuzzing) {
        Duration::ZERO
    } else {
        t0.elapsed()
    }
}

/// What the crates above do where this one cannot: it knows neither the
/// session log nor the guard pages of fibers.
pub struct Hooks {
    /// Reports the message of [`fatal`].
    pub report: fn(&str),
    /// Runs before a heap turns its memory into inaccessible reservations.
    pub before_release: fn(),
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

/// Only the first call counts.
pub fn set_hooks(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

fn before_release() {
    if let Some(h) = HOOKS.get() {
        (h.before_release)();
    }
}

/// Reports a condition the process cannot continue from, then exits.
pub fn fatal(msg: &str) -> ! {
    match HOOKS.get() {
        Some(h) => (h.report)(msg),
        None => eprintln!("{msg}"),
    }
    exit(1)
}
