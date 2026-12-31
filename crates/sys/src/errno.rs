//! The OS errors the file-like layers answer with and test for.

use std::io::{self, ErrorKind};

use rustix::io::Errno;

pub fn not_found() -> io::Error {
    Errno::NOENT.into()
}

pub fn is_a_directory() -> io::Error {
    Errno::ISDIR.into()
}

pub fn not_a_directory() -> io::Error {
    Errno::NOTDIR.into()
}

/// True when the OS rejected a call due to temporary descriptor or memory
/// exhaustion (`EMFILE`, `ENFILE`, `ENOBUFS`, `ENOMEM`).
pub fn is_resource_exhausted(e: &io::Error) -> bool {
    if e.kind() == ErrorKind::OutOfMemory {
        return true;
    }
    #[cfg(unix)]
    if matches!(
        Errno::from_io_error(e),
        Some(Errno::MFILE | Errno::NFILE | Errno::NOBUFS | Errno::NOMEM)
    ) {
        return true;
    }
    false
}

pub fn is_directory(e: &io::Error) -> bool {
    e.kind() == ErrorKind::IsADirectory
}

pub fn is_not_directory(e: &io::Error) -> bool {
    e.kind() == ErrorKind::NotADirectory
}
