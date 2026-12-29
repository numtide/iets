//! Other programs, with files for their input and output, and the processor time of a thread.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Result;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The environment of a program.
pub struct Environment<'a> {
    /// It gets the variables of this process, but not those whose names start with this text, which is not empty.
    pub hidden: &'a [u8],
    /// More variables, `NAME=VALUE`.
    pub extra: &'a [&'a [u8]],
}

/// Runs a program and gives its exit status. The first of `args` is its name. `input` and `output` are the paths of files.
/// The messages of the program go nowhere.
pub fn run(args: &[&[u8]], environment: Environment, input: Option<&[u8]>, output: &[u8]) -> Result<i32> {
    let [name, args @ ..] = args else { return Err(std::io::ErrorKind::InvalidInput.into()) };
    let input = input.map_or(Ok(Stdio::null()), |path| File::open(OsStr::from_bytes(path)).map(Stdio::from))?;
    let output = File::options().write(true).create(true).truncate(true).mode(0o600).open(OsStr::from_bytes(output))?;
    let mut command = Command::new(OsStr::from_bytes(name));
    command.args(args.iter().map(|arg| OsStr::from_bytes(arg))).stdin(input).stdout(output).stderr(Stdio::null());
    for (name, _) in std::env::vars_os().filter(|(name, _)| name.as_bytes().starts_with(environment.hidden)) {
        command.env_remove(name);
    }
    for variable in environment.extra {
        let end = variable.iter().position(|&c| c == b'=').unwrap_or(variable.len());
        let value = variable.get(end + 1..).unwrap_or_default();
        command.env(OsStr::from_bytes(&variable[..end]), OsStr::from_bytes(value));
    }
    let status = command.status()?;
    // As a shell does it for a program that a signal ended.
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// The processor time that this thread has used outside of the system. One page fault can take 300 ms in the system, if it has to make
/// place for a large page.
pub fn thread_time() -> Duration {
    #[cfg(target_os = "macos")]
    // SAFETY: it only returns the thread.
    return crate::macos::time_of(unsafe { libc::pthread_self() }).map_or(Duration::ZERO, |[own, _]| own);
    #[cfg(not(target_os = "macos"))]
    duration(usage(libc::RUSAGE_THREAD).ru_utime)
}

/// The processor time that the system has used for all threads of this process.
pub fn system_time() -> Duration {
    duration(usage(libc::RUSAGE_SELF).ru_stime)
}

fn usage(who: i32) -> libc::rusage {
    // SAFETY: numbers, and the call writes only this place.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(who, &mut usage);
        usage
    }
}

fn duration(time: libc::timeval) -> Duration {
    Duration::new(time.tv_sec as u64, time.tv_usec as u32 * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_output_and_status() {
        let file = |name: &str| format!("/tmp/native-program-{}-{name}", std::process::id()).into_bytes();
        let (input, output) = (file("in"), file("out"));
        let path = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
        std::fs::write(path(&input), "a\nb\n").unwrap();
        let environment = || Environment { hidden: b"HO", extra: &[b"X=x y"] };
        assert_eq!(run(&[b"sh", b"-c", b"cat; exit 3"], environment(), Some(&input), &output).unwrap(), 3);
        assert_eq!(std::fs::read(path(&output)).unwrap(), b"a\nb\n");
        assert_eq!(run(&[b"sh", b"-c", b"echo $X$HOME; test \"$PATH\""], environment(), None, &output).unwrap(), 0);
        assert_eq!(std::fs::read(path(&output)).unwrap(), b"x y\n");
        assert_eq!(run(&[b"no-such-program"], environment(), None, &output).unwrap_err().raw_os_error(), Some(2));
        std::fs::remove_file(path(&input)).unwrap();
        std::fs::remove_file(path(&output)).unwrap();
    }
}
