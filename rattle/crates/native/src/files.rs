//! Whole files: read into one buffer or into memory of the caller, or mapped.

use std::io::{Error, ErrorKind, Result};

unsafe extern "C" {
    fn native_read_file(
        dir: i32,
        path: *const u8,
        length: usize,
        to: *mut u8,
        room: usize,
        follow: i32,
        facts: &mut Facts,
    ) -> i64;
    fn native_map_file(dir: i32, path: *const u8, length: usize, after: usize, size: &mut usize) -> i64;
    fn access(path: *const u8, mode: i32) -> i32;
    fn geteuid() -> u32;
}

/// What the status of a file says.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Facts {
    /// The time of the last change, in seconds since 1970.
    pub changed: i64,
    pub mode: u32,
}

const R_OK: i32 = 4;
const W_OK: i32 = 2;

/// Whether this user can read and write a file or a folder.
pub fn is_writable(path: &[u8]) -> bool {
    has_rights(path, R_OK | W_OK)
}

pub fn is_readable(path: &[u8]) -> bool {
    has_rights(path, R_OK)
}

fn has_rights(path: &[u8], rights: i32) -> bool {
    let path = [path, b"\0"].concat();
    unsafe { access(path.as_ptr(), rights) == 0 }
}

pub fn is_root() -> bool {
    unsafe { geteuid() == 0 }
}

/// The folder for paths that start at the working directory. Any other number is an open folder's: a path that starts there
/// saves the walk to it.
pub const HERE: i32 = -1;

/// After each text, `FileReader` and `map` keep this many readable bytes, for code that reads whole lanes.
pub const AFTER: usize = 32;

const PAGE: usize = 4096;

/// Reads a regular file to the start of `to`, and gives its size. If that is over the length of `to`, the file isn't there.
/// Any other file gives the error of a folder. `UnexpectedEof` says that the file is shorter than its status says.
///
/// Zen 4 copies to the start of a page twice as fast as to most addresses, and 7 times as fast as to one that isn't a
/// multiple of 16.
pub fn read_into(dir: i32, path: &[u8], to: &mut [u8]) -> Result<usize> {
    read_with_facts(dir, path, to, true).map(|(size, _)| size)
}

/// As `read_into`. Without `follow`, a link is an error.
pub fn read_with_facts(dir: i32, path: &[u8], to: &mut [u8], follow: bool) -> Result<(usize, Facts)> {
    let mut facts = Facts::default();
    let (at, room) = (to.as_mut_ptr(), to.len());
    let size = unsafe { native_read_file(dir, path.as_ptr(), path.len(), at, room, follow as i32, &mut facts) };
    Ok((check(size)?, facts))
}

/// Holds the text of the file that it read last.
pub struct FileReader {
    buffer: Vec<u8>,
}

impl FileReader {
    pub fn new() -> FileReader {
        FileReader { buffer: vec![0; 256 << 10] }
    }

    pub fn read(&mut self, dir: i32, path: &[u8]) -> Result<&[u8]> {
        loop {
            let start = self.buffer.as_ptr().addr().wrapping_neg() % PAGE;
            let end = self.buffer.len() - AFTER;
            let size = read_into(dir, path, &mut self.buffer[start..end])?;
            if size <= end - start {
                return Ok(&self.buffer[start..start + size]);
            }
            self.buffer = vec![0; size.max(2 * self.buffer.len()) + PAGE + AFTER];
        }
    }
}

/// Maps a large file for the rest of the process. It has to be not empty. `vm::discard` gives its memory back,
/// and the next access reads the file again.
///
/// # Safety
/// Nobody changes the file. If it becomes shorter, an access ends the process.
pub unsafe fn map(dir: i32, path: &[u8]) -> Result<&'static [u8]> {
    let mut size = 0;
    let at = check(unsafe { native_map_file(dir, path.as_ptr(), path.len(), AFTER, &mut size) })?;
    Ok(unsafe { std::slice::from_raw_parts(std::ptr::without_provenance(at), size) })
}

const NO_DATA: i64 = -61;

fn check(result: i64) -> Result<usize> {
    match result {
        NO_DATA => Err(ErrorKind::UnexpectedEof.into()),
        ..0 => Err(Error::from_raw_os_error(-result as i32)),
        _ => Ok(result as usize),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_std_reads() {
        let mut reader = FileReader::new();
        let own = std::env::current_exe().unwrap();
        let path = own.to_str().unwrap();
        assert!(reader.read(HERE, path.as_bytes()).unwrap() == std::fs::read(path).unwrap(), "{path}");
    }

    /// The status of such a file has no size, and Nix reads as many bytes as the status says.
    #[test]
    fn files_without_a_size_are_empty() {
        let mut reader = FileReader::new();
        for path in ["/proc/self/cmdline", "/proc/filesystems"] {
            assert_eq!(reader.read(HERE, path.as_bytes()).unwrap(), b"", "{path}");
        }
    }

    /// `/sys/kernel/uevent_seqnum` is shorter than the page that its status gives.
    #[test]
    fn a_short_file_is_an_error() {
        let error = FileReader::new().read(HERE, b"/sys/kernel/uevent_seqnum").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn maps_with_zeros_after_the_end() {
        let path = format!("/tmp/native-map-{}", std::process::id());
        for size in [1, 4063, 4064, 4065, 4096, 8192, 100_000] {
            std::fs::write(&path, vec![7; size]).unwrap();
            let bytes = unsafe { map(HERE, path.as_bytes()).unwrap() };
            assert!(bytes == vec![7; size]);
            let after = unsafe { std::slice::from_raw_parts(bytes.as_ptr().add(size), AFTER) };
            assert_eq!(after, [0; AFTER]);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn gives_the_error_of_the_system() {
        let link = read_with_facts(HERE, b"/proc/self/exe", &mut [], false).err().unwrap();
        assert_eq!(link.raw_os_error(), Some(40));
        let mut reader = FileReader::new();
        for (path, error) in [("/", 21), ("/dev/null", 21), ("/dev/zero", 21), ("/none", 2), ("/a\0b", 22)] {
            assert_eq!(reader.read(HERE, path.as_bytes()).unwrap_err().raw_os_error(), Some(error));
        }
        assert_eq!(unsafe { map(HERE, b"/none") }.unwrap_err().raw_os_error(), Some(2));
    }
}
