//! Whole files: read into one buffer or into memory of the caller, or mapped.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{Error, Read, Result};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::ptr::null_mut;

use libc::{MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED, MAP_POPULATE, MAP_PRIVATE, PROT_READ};

use crate::vm::LEAST_PAGE;

/// What the status of a file says.
#[derive(Clone, Copy, Default)]
pub struct Facts {
    /// The time of the last change, in seconds since 1970.
    pub changed: i64,
    pub mode: u32,
}

/// Whether this user can read and write a file or a folder.
pub fn is_writable(path: &[u8]) -> bool {
    let path = std::ffi::CString::new(path);
    // SAFETY: the text has a zero at its end.
    path.is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::R_OK | libc::W_OK) == 0 })
}

pub fn is_root() -> bool {
    // SAFETY: it only returns a number.
    unsafe { libc::geteuid() == 0 }
}

/// After each text, `FileReader` and `map` keep this many readable bytes, for code that reads whole lanes.
pub const AFTER: usize = 32;

/// Nix refuses each file that isn't regular with one text, so all of them get the error of a folder.
///
/// Without `follow`, a link is an error, and the caller knows that the path is no pipe or device.
pub fn open(path: &[u8], follow: bool) -> Result<(File, Metadata)> {
    if path.contains(&0) {
        return Err(Error::from_raw_os_error(libc::EINVAL));
    }
    let path = OsStr::from_bytes(path);
    let regular = |about: Metadata| if about.is_file() { Ok(about) } else { Err(Error::from_raw_os_error(libc::EISDIR)) };
    if follow {
        // An open ends the wait of the writer of a pipe, and then Nix, which opens it again for its error, waits for ever.
        regular(std::fs::metadata(path)?)?;
    }
    // An open of a pipe waits for a writer without O_NONBLOCK.
    let flags = if follow { libc::O_NONBLOCK } else { libc::O_NONBLOCK | libc::O_NOFOLLOW };
    let file = File::options().read(true).custom_flags(flags).open(path)?;
    let about = regular(file.metadata()?)?;
    Ok((file, about))
}

/// Reads a regular file to the start of `to`, and gives its size. If that is over the length of `to`, the file isn't there.
/// Any other file gives the error of a folder. `UnexpectedEof` says that the file is shorter than its status says.
/// Nix takes the size from the status, so a file in `/proc` is empty.
///
/// Zen 4 copies to the start of a page twice as fast as to most addresses, and 7 times as fast as to one that isn't a
/// multiple of 16.
pub fn read_into(path: &[u8], to: &mut [u8]) -> Result<usize> {
    read_with_facts(path, to, true).map(|(size, _)| size)
}

/// As `read_into`. Without `follow`, a link is an error.
pub fn read_with_facts(path: &[u8], to: &mut [u8], follow: bool) -> Result<(usize, Facts)> {
    let (mut file, about) = open(path, follow)?;
    let size = about.len() as usize;
    if let Some(room) = to.get_mut(..size) {
        file.read_exact(room)?;
    }
    Ok((size, Facts { changed: about.mtime(), mode: about.mode() }))
}

/// Holds the text of the file that it read last.
pub struct FileReader {
    buffer: Vec<u8>,
}

impl FileReader {
    pub fn new() -> FileReader {
        FileReader { buffer: vec![0; 256 << 10] }
    }

    pub fn read(&mut self, path: &[u8]) -> Result<&[u8]> {
        loop {
            let start = self.buffer.as_ptr().addr().wrapping_neg() % LEAST_PAGE;
            let end = self.buffer.len() - AFTER;
            let size = read_into(path, &mut self.buffer[start..end])?;
            if size <= end - start {
                return Ok(&self.buffer[start..start + size]);
            }
            self.buffer = vec![0; size.max(2 * self.buffer.len()) + LEAST_PAGE + AFTER];
        }
    }
}

/// Maps a large file for the rest of the process. It has to be not empty. `vm::discard` gives its memory back,
/// and the next access reads the file again.
///
/// # Safety
/// Nobody changes the file. If it becomes shorter, an access ends the process.
pub unsafe fn map(path: &[u8]) -> Result<&'static [u8]> {
    let (file, about) = open(path, true)?;
    let size = about.len() as usize;
    let (mut at, mut flags) = (null_mut(), MAP_PRIVATE | MAP_POPULATE);
    if size.next_multiple_of(LEAST_PAGE) - size < AFTER {
        // The last page has too few zeros, so another one follows it.
        at = area(null_mut(), size + AFTER, MAP_PRIVATE | MAP_ANONYMOUS, -1)?;
        flags |= MAP_FIXED;
    }
    let at = area(at, size, flags, file.as_raw_fd())?;
    Ok(unsafe { std::slice::from_raw_parts(at, size) })
}

fn area(at: *mut u8, bytes: usize, flags: i32, file: i32) -> Result<*mut u8> {
    // SAFETY: only `map` uses MAP_FIXED, for an area of its own.
    let got = unsafe { libc::mmap(at.cast(), bytes, PROT_READ, flags, file, 0) };
    if got == MAP_FAILED { Err(Error::last_os_error()) } else { Ok(got.cast()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn reads_what_std_reads() {
        let mut reader = FileReader::new();
        let own = std::env::current_exe().unwrap();
        let path = own.to_str().unwrap();
        assert!(reader.read(path.as_bytes()).unwrap() == std::fs::read(path).unwrap(), "{path}");
    }

    /// The status of such a file has no size, and Nix reads as many bytes as the status says.
    #[test]
    fn files_without_a_size_are_empty() {
        let mut reader = FileReader::new();
        for path in ["/proc/self/cmdline", "/proc/filesystems"] {
            assert_eq!(reader.read(path.as_bytes()).unwrap(), b"", "{path}");
        }
    }

    /// `/sys/kernel/uevent_seqnum` is shorter than the page that its status gives.
    #[test]
    fn a_short_file_is_an_error() {
        let error = FileReader::new().read(b"/sys/kernel/uevent_seqnum").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn maps_with_zeros_after_the_end() {
        let path = format!("/tmp/native-map-{}", std::process::id());
        for size in [1, 4063, 4064, 4065, 4096, 8192, 100_000] {
            std::fs::write(&path, vec![7; size]).unwrap();
            let bytes = unsafe { map(path.as_bytes()).unwrap() };
            assert!(bytes == vec![7; size]);
            let after = unsafe { std::slice::from_raw_parts(bytes.as_ptr().add(size), AFTER) };
            assert_eq!(after, [0; AFTER]);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_writer_of_a_pipe_still_waits() {
        let path = std::env::temp_dir().join(format!("native-pipe-{}", std::process::id()));
        assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
        let writer = std::thread::spawn({
            let path = path.clone();
            move || File::options().write(true).open(path).unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        let error = FileReader::new().read(path.as_os_str().as_bytes()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EISDIR));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!writer.is_finished());
        File::open(&path).unwrap();
        writer.join().unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn gives_the_error_of_the_system() {
        let link = read_with_facts(b"/proc/self/exe", &mut [], false).err().unwrap();
        assert_eq!(link.raw_os_error(), Some(40));
        let mut reader = FileReader::new();
        for (path, error) in [("/", 21), ("/dev/null", 21), ("/dev/zero", 21), ("/none", 2), ("/a\0b", 22)] {
            assert_eq!(reader.read(path.as_bytes()).unwrap_err().raw_os_error(), Some(error));
        }
        assert_eq!(unsafe { map(b"/none") }.unwrap_err().raw_os_error(), Some(2));
    }
}
