//! Whole files: read into one buffer or into memory of the caller, or mapped.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Result};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::ptr::null_mut;

#[cfg(target_os = "macos")]
use crate::macos::MAP_POPULATE;
#[cfg(not(target_os = "macos"))]
use libc::MAP_POPULATE;
use libc::{MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use libc::{O_NOFOLLOW, O_NONBLOCK};

use crate::below::Below;
use crate::vm::{LEAST_PAGE, PAGE};

/// What the status of a file says.
#[derive(Clone, Copy, Default)]
pub struct Facts {
    pub size: usize,
    /// The time of the last change, in seconds since 1970.
    pub changed: i64,
    pub mode: u32,
}

/// Whether this user can read and write a file or a folder.
pub fn is_writable(path: &[u8]) -> bool {
    has_rights(path, libc::R_OK | libc::W_OK)
}

pub fn is_readable(path: &[u8]) -> bool {
    has_rights(path, libc::R_OK)
}

fn has_rights(path: &[u8], rights: i32) -> bool {
    let path = std::ffi::CString::new(path);
    // SAFETY: the text has a zero at its end.
    path.is_ok_and(|path| unsafe { libc::access(path.as_ptr(), rights) == 0 })
}

pub fn is_root() -> bool {
    // SAFETY: it only returns a number.
    unsafe { libc::geteuid() == 0 }
}

/// After each text, `map` has this many zeros, for code that reads whole lanes.
pub const AFTER: usize = 64;

/// A file that the evaluator reads itself.
pub enum OnDisk<'p> {
    /// No file is forbidden.
    Free(Cow<'p, [u8]>),
    /// What is not below the folder can be forbidden.
    Below(Below),
}

/// A regular file.
pub struct Opened {
    file: File,
    pub facts: Facts,
}

impl OnDisk<'_> {
    /// Nix refuses each file that isn't regular with one text, so all of them get the error of a folder.
    /// Without `follow`, a link is an error. For a file below a folder, it always is.
    pub fn open(&self, follow: bool) -> Result<Opened> {
        // An open of a pipe waits for a writer without O_NONBLOCK.
        let file = match self {
            OnDisk::Free(path) if path.contains(&0) => return Err(Error::from_raw_os_error(libc::EINVAL)),
            OnDisk::Free(path) => {
                let flags = if follow { O_NONBLOCK } else { O_NONBLOCK | O_NOFOLLOW };
                File::options().read(true).custom_flags(flags).open(OsStr::from_bytes(path))?
            }
            OnDisk::Below(file) => file.open(O_NONBLOCK)?,
        };
        let about = file.metadata()?;
        if !about.is_file() {
            return Err(Error::from_raw_os_error(libc::EISDIR));
        }
        Ok(Opened { file, facts: Facts { size: about.len() as usize, changed: about.mtime(), mode: about.mode() } })
    }
}

impl Opened {
    /// Reads the file to the start of `to`, and gives its size. If that is over the length of `to`, the file isn't there.
    /// `UnexpectedEof` says that the file is shorter than its status says. Nix takes the size from the status, so a file in
    /// `/proc` is empty.
    ///
    /// Zen 4 copies to the start of a page twice as fast as to most addresses, and 7 times as fast as to one that isn't a
    /// multiple of 16.
    pub fn read_into(&mut self, to: &mut [u8]) -> Result<usize> {
        let size = self.facts.size;
        if let Some(room) = to.get_mut(..size) {
            self.file.read_exact(room)?;
        }
        Ok(size)
    }

    pub fn read_all(self) -> Result<Vec<u8>> {
        let size = self.facts.size;
        let mut text = Vec::new();
        text.try_reserve_exact(size + 1)?;
        self.file.take(size as u64).read_to_end(&mut text)?;
        if text.len() < size { Err(ErrorKind::UnexpectedEof.into()) } else { Ok(text) }
    }
}

/// Reads files of any size with little memory.
pub struct FileReader {
    buffer: Vec<u8>,
}

impl FileReader {
    const PART: usize = 256 << 10;

    pub fn new() -> FileReader {
        FileReader { buffer: vec![0; Self::PART + LEAST_PAGE] }
    }

    /// Gives the size of the file and a part of it, again and again. A file without bytes has one part.
    pub fn read(&mut self, file: &mut Opened, to: &mut dyn FnMut(usize, &[u8])) -> Result<()> {
        let size = file.facts.size;
        // See `Opened::read_into`.
        let start = self.buffer.as_ptr().addr().wrapping_neg() % LEAST_PAGE;
        let mut left = size;
        loop {
            let part = &mut self.buffer[start..start + left.min(Self::PART)];
            file.file.read_exact(part)?;
            to(size, part);
            left -= part.len();
            if left == 0 {
                return Ok(());
            }
        }
    }
}

/// Maps a large file for the rest of the process, with `AFTER` zeros after its bytes. The second result is the part that is
/// mapped: `vm::let_go` gives its memory back, and the next access reads the file again.
///
/// The rest after the last whole page is a copy, because a map shows there what somebody adds to the file.
///
/// # Safety
/// Nobody changes the bytes of the file. If it becomes shorter, an access ends the process.
pub unsafe fn map(Opened { file, facts }: &Opened) -> Result<(&'static [u8], &'static [u8])> {
    let size = facts.size;
    let mapped = size - size % PAGE;
    let start = area(null_mut(), size + AFTER, PROT_READ, MAP_PRIVATE | MAP_POPULATE, file.as_raw_fd())?;
    let own = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    let rest = area(start.wrapping_add(mapped), size - mapped + AFTER, PROT_READ | PROT_WRITE, own, -1)?;
    // SAFETY: nobody else has the area yet.
    let all = unsafe {
        file.read_exact_at(std::slice::from_raw_parts_mut(rest, size - mapped), mapped as u64)?;
        std::slice::from_raw_parts(start, size + AFTER)
    };
    Ok((all, &all[..mapped]))
}

fn area(at: *mut u8, bytes: usize, rights: i32, flags: i32, file: i32) -> Result<*mut u8> {
    // SAFETY: only `map` uses MAP_FIXED, for an area of its own.
    let got = unsafe { libc::mmap(at.cast(), bytes, rights, flags, file, 0) };
    if got == MAP_FAILED { Err(Error::last_os_error()) } else { Ok(got.cast()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(path: &str, follow: bool) -> Result<Opened> {
        OnDisk::Free(path.as_bytes().into()).open(follow)
    }

    fn text_of(reader: &mut FileReader, path: &str) -> Result<Vec<u8>> {
        let mut text = Vec::new();
        reader.read(&mut opened(path, true)?, &mut |size, part| {
            assert!(part.len() <= size && part.len() <= FileReader::PART);
            text.extend_from_slice(part);
        })?;
        Ok(text)
    }

    #[test]
    fn reads_what_std_reads() {
        let mut reader = FileReader::new();
        let own = std::env::current_exe().unwrap();
        let path = own.to_str().unwrap();
        assert!(text_of(&mut reader, path).unwrap() == std::fs::read(path).unwrap(), "{path}");
        let path = format!("/tmp/native-read-{}", std::process::id());
        for size in [0, 1, FileReader::PART - 1, FileReader::PART, FileReader::PART + 1, 2 * FileReader::PART] {
            let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &bytes).unwrap();
            assert!(text_of(&mut reader, &path).unwrap() == bytes, "{size}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// The status of such a file has no size, and Nix reads as many bytes as the status says.
    #[cfg(target_os = "linux")]
    #[test]
    fn files_without_a_size_are_empty() {
        let mut reader = FileReader::new();
        for path in ["/proc/self/cmdline", "/proc/filesystems"] {
            assert_eq!(text_of(&mut reader, path).unwrap(), b"", "{path}");
        }
    }

    /// `/sys/kernel/uevent_seqnum` is shorter than the page that its status gives.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_short_file_is_an_error() {
        let error = text_of(&mut FileReader::new(), "/sys/kernel/uevent_seqnum").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn maps_with_zeros_after_the_end() {
        let path = format!("/tmp/native-map-{}", std::process::id());
        for size in [0, 1, 4031, 4032, 4033, 4096, 8192, 100_000] {
            std::fs::write(&path, vec![7; size]).unwrap();
            let (all, mapped) = unsafe { map(&opened(&path, true).unwrap()).unwrap() };
            let mut longer = File::options().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut longer, &[8; 100]).unwrap();
            unsafe { crate::vm::let_go(mapped.as_ptr(), mapped.len()).unwrap() };
            let (bytes, after) = all.split_at(size);
            assert!(bytes == vec![7; size]);
            assert_eq!(after, [0; AFTER]);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn gives_the_error_of_the_system() {
        let link = format!("/tmp/native-link-{}", std::process::id());
        std::os::unix::fs::symlink("/", &link).unwrap();
        let error = opened(&link, false).err().unwrap();
        std::fs::remove_file(&link).unwrap();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        let mut reader = FileReader::new();
        for (path, error) in [("/", 21), ("/dev/null", 21), ("/dev/zero", 21), ("/none", 2), ("/a\0b", 22)] {
            assert_eq!(text_of(&mut reader, path).unwrap_err().raw_os_error(), Some(error));
        }
    }
}
