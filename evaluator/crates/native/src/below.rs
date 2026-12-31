//! Files below a folder. The way to them goes through no link, also if another process makes one at this moment.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{Error, Result};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::ptr::NonNull;
use std::sync::Arc;
#[cfg(not(target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use libc::{AT_SYMLINK_NOFOLLOW, DIR, O_CLOEXEC, O_DIRECTORY, O_NOFOLLOW, PATH_MAX};

use crate::files::Facts;

/// To go through a folder, not to list it.
#[cfg(not(target_os = "macos"))]
const PASS: i32 = O_DIRECTORY | libc::O_PATH;
#[cfg(target_os = "macos")]
const PASS: i32 = O_DIRECTORY;

/// A file below a folder. The errors `NotFound` and `InvalidInput` are sure: for each other one, the reason can be a link.
#[derive(Clone)]
pub struct Below {
    top: Arc<File>,
    path: Vec<u8>,
}

/// Opens the folder that all is below. There can be links on the way to it.
pub fn open_top(folder: &[u8]) -> Result<File> {
    File::options().read(true).custom_flags(PASS).open(OsStr::from_bytes(folder))
}

impl Below {
    /// `None` if the path is not a plain one: a part of it is empty, `.` or `..`.
    pub fn new(top: Arc<File>, path: Vec<u8>) -> Option<Below> {
        let is_plain = path.split(|&c| c == b'/').all(|part| !matches!(part, b"" | b"." | b".."));
        is_plain.then_some(Below { top, path })
    }

    pub fn open(&self, flags: i32) -> Result<File> {
        open(&self.top, &self.path, flags)
    }

    /// The folder of the file, or `None` if that is `top`, and the name of the file.
    fn folder(&self) -> Result<(Option<File>, CString)> {
        let Some(slash) = self.path.iter().rposition(|&c| c == b'/') else {
            return Ok((None, CString::new(&self.path[..])?));
        };
        Ok((Some(open(&self.top, &self.path[..slash], PASS)?), CString::new(&self.path[slash + 1..])?))
    }

    /// The status of the file, or of the link that it is.
    pub fn status(&self) -> Result<Facts> {
        let (folder, name) = self.folder()?;
        status_in(folder.as_ref().unwrap_or(&self.top).as_raw_fd(), &name)
    }

    pub fn read_link(&self) -> Result<Vec<u8>> {
        let (folder, name) = self.folder()?;
        let folder = folder.as_ref().unwrap_or(&self.top).as_raw_fd();
        let mut text = vec![0; PATH_MAX as usize];
        // SAFETY: the name has a zero at its end, and the size is that of the buffer.
        let size = unsafe { libc::readlinkat(folder, name.as_ptr(), text.as_mut_ptr().cast(), text.len()) };
        match usize::try_from(size) {
            Err(_) => Err(Error::last_os_error()),
            // The rest is missing.
            Ok(size) if size == text.len() => Err(Error::from_raw_os_error(libc::ENAMETOOLONG)),
            Ok(size) => {
                text.truncate(size);
                Ok(text)
            }
        }
    }

    /// The names in the folder, each with the type of the file as in `Facts::mode`.
    pub fn list(&self) -> Result<Names> {
        let folder = self.open(O_DIRECTORY)?;
        // SAFETY: the number is that of an open folder. After a success it belongs to the list.
        let list = NonNull::new(unsafe { libc::fdopendir(folder.as_raw_fd()) }).ok_or_else(Error::last_os_error)?;
        _ = folder.into_raw_fd();
        Ok(Names(list))
    }
}

pub struct Names(NonNull<DIR>);

impl Iterator for Names {
    type Item = Result<(Vec<u8>, u32)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // SAFETY: the list is open, and only this thread has it. The entry stays until the next call.
            let (name, kind) = unsafe {
                *error_number() = 0;
                let Some(entry) = libc::readdir(self.0.as_ptr()).as_ref() else {
                    return (*error_number() != 0).then(|| Err(Error::last_os_error()));
                };
                (CStr::from_ptr(entry.d_name.as_ptr()), entry.d_type)
            };
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let mode = if kind == libc::DT_UNKNOWN {
                // SAFETY: the list is open.
                match status_in(unsafe { libc::dirfd(self.0.as_ptr()) }, name) {
                    Ok(facts) => facts.mode,
                    Err(error) => return Some(Err(error)),
                }
            } else {
                u32::from(kind) << 12
            };
            return Some(Ok((name.to_bytes().to_vec(), mode)));
        }
    }
}

impl Drop for Names {
    fn drop(&mut self) {
        // SAFETY: nobody else has it.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

/// `errno`
fn error_number() -> *mut i32 {
    // SAFETY: it only gives an address of this thread.
    #[cfg(not(target_os = "macos"))]
    return unsafe { libc::__errno_location() };
    #[cfg(target_os = "macos")]
    return unsafe { libc::__error() };
}

fn status_in(folder: i32, name: &CStr) -> Result<Facts> {
    let mut about = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the name has a zero at its end, and a success fills `about`.
    let about = unsafe {
        if libc::fstatat(folder, name.as_ptr(), about.as_mut_ptr(), AT_SYMLINK_NOFOLLOW) != 0 {
            return Err(Error::last_os_error());
        }
        about.assume_init()
    };
    Ok(Facts { size: about.st_size as usize, changed: about.st_mtime, mode: about.st_mode as u32 })
}

fn open(top: &File, path: &[u8], flags: i32) -> Result<File> {
    #[cfg(not(target_os = "macos"))]
    if let Some(opened) = open_at_once(top, path, flags) {
        return opened;
    }
    open_by_parts(top, path, flags)
}

/// `None`: the kernel is too old, or a filter for system calls does not know this one.
#[cfg(not(target_os = "macos"))]
fn open_at_once(top: &File, path: &[u8], flags: i32) -> Option<Result<File>> {
    static IS_THERE: AtomicBool = AtomicBool::new(true);
    if !IS_THERE.load(Relaxed) {
        return None;
    }
    let path = match CString::new(path) {
        Ok(path) => path,
        Err(error) => return Some(Err(error.into())),
    };
    // SAFETY: it has only numbers.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: the path has a zero at its end, and the size is that of `how`.
    let number =
        unsafe { libc::syscall(libc::SYS_openat2, top.as_raw_fd(), path.as_ptr(), &raw const how, size_of_val(&how)) };
    if number >= 0 {
        // SAFETY: the number is new.
        return Some(Ok(unsafe { File::from_raw_fd(number as i32) }));
    }
    let error = Error::last_os_error();
    if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) {
        IS_THERE.store(false, Relaxed);
        return None;
    }
    Some(Err(error))
}

fn open_by_parts(top: &File, path: &[u8], flags: i32) -> Result<File> {
    let mut parts = path.split(|&c| c == b'/').peekable();
    let mut folder: Option<File> = None;
    loop {
        let part = CString::new(parts.next().unwrap_or_default())?;
        let is_last = parts.peek().is_none();
        let flags = if is_last { flags } else { PASS };
        let at = folder.as_ref().unwrap_or(top).as_raw_fd();
        // SAFETY: the name has a zero at its end.
        let number = unsafe { libc::openat(at, part.as_ptr(), flags | O_NOFOLLOW | O_CLOEXEC) };
        if number < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: the number is new.
        let file = unsafe { File::from_raw_fd(number) };
        if is_last {
            return Ok(file);
        }
        folder = Some(file);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    use super::*;

    /// On macOS and with an old kernel, these are the same.
    const WAYS: [fn(&File, &[u8], i32) -> Result<File>; 2] = [open, open_by_parts];

    /// `top` is behind a link. `in` has all, and `out` is beside it.
    fn folder(name: &str) -> (std::path::PathBuf, Arc<File>) {
        let folder = std::env::temp_dir().join(format!("below-{name}-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("in/a/b")).unwrap();
        std::fs::create_dir_all(folder.join("out")).unwrap();
        for file in ["in/file", "in/a/file", "in/a/b/file"] {
            std::fs::write(folder.join(file), "good").unwrap();
        }
        std::fs::write(folder.join("out/file"), "secret").unwrap();
        symlink("in", folder.join("top")).unwrap();
        let top = open_top(folder.join("top").as_os_str().as_bytes()).unwrap();
        (folder, Arc::new(top))
    }

    fn below(top: &Arc<File>, path: &str) -> Below {
        Below::new(top.clone(), path.as_bytes().to_vec()).expect("a plain path")
    }

    #[test]
    fn no_way_goes_through_a_link() {
        let (folder, top) = folder("ways");
        for (target, link) in [("../../out", "in/a/up"), ("b", "in/a/beside"), ("file", "in/link"), ("none", "in/dead")]
        {
            symlink(target, folder.join(link)).unwrap();
        }
        let cases = [
            ("file", Some(true)),
            ("a/file", Some(true)),
            ("a/b/file", Some(true)),
            ("a/b", Some(true)),
            ("none", Some(false)),
            ("a/none/file", Some(false)),
            ("link", None),
            ("dead", None),
            ("a/up", None),
            ("a/up/file", None),
            ("a/up/none", None),
            ("a/beside/file", None),
            ("file/none", None),
        ];
        for (path, is_there) in cases {
            for open in WAYS {
                let found = match open(&top, path.as_bytes(), 0) {
                    Ok(file) => {
                        assert_eq!(
                            file.metadata().unwrap().ino(),
                            std::fs::metadata(folder.join("in").join(path)).unwrap().ino()
                        );
                        Some(true)
                    }
                    Err(error) => (error.kind() == ErrorKind::NotFound).then_some(false),
                };
                assert_eq!(found, is_there, "{path}");
            }
        }
        for path in ["", "/", "a/", "/a", "a//b", ".", "a/.", "..", "a/../b"] {
            assert!(Below::new(top.clone(), path.as_bytes().to_vec()).is_none(), "{path}");
        }
        assert_eq!(below(&top, "a/up").read_link().unwrap(), b"../../out");
        assert_eq!(below(&top, "link").status().unwrap().mode >> 12, 0o12);
        assert_eq!(below(&top, "a/file").status().unwrap().size, 4);
        assert_eq!(below(&top, "file").read_link().unwrap_err().kind(), ErrorKind::InvalidInput);
        for error in [
            below(&top, "a/up/file").status().err(),
            below(&top, "file").read_link().err(),
            below(&top, "a/up").list().err(),
        ] {
            assert_ne!(error.expect("an error").kind(), ErrorKind::NotFound);
        }
        let mut names: Vec<_> = below(&top, "a").list().unwrap().map(Result::unwrap).collect();
        names.sort();
        let want = [("b", 0o4), ("beside", 0o12), ("file", 0o10), ("up", 0o12)];
        assert_eq!(names, want.map(|(name, kind)| (name.as_bytes().to_vec(), kind << 12)));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_link_that_comes_and_goes() {
        let (folder, top) = folder("turns");
        let (place, away, link) = (folder.join("in/a"), folder.join("away"), folder.join("link"));
        symlink("../out", &link).unwrap();
        let is_over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !is_over.load(Relaxed) {
                    std::fs::rename(&place, &away).unwrap();
                    std::fs::rename(&link, &place).unwrap();
                    std::fs::rename(&place, &link).unwrap();
                    std::fs::rename(&away, &place).unwrap();
                }
            });
            let (mut good, mut bad, mut refused) = (0, 0, 0);
            for i in 0..100_000 {
                let mut text = String::new();
                match WAYS[i % WAYS.len()](&top, b"a/file", 0) {
                    Ok(mut file) => {
                        let is_good = file.read_to_string(&mut text).is_ok() && text == "good";
                        *if is_good { &mut good } else { &mut bad } += 1;
                    }
                    Err(error) => refused += usize::from(error.kind() != ErrorKind::NotFound),
                }
            }
            // The other thread goes on until this, so there is no assertion before it.
            is_over.store(true, Relaxed);
            assert!(good > 0 && refused > 0 && bad == 0, "{good} good, {bad} bad, {refused} refused");
        });
        std::fs::remove_dir_all(folder).unwrap();
    }
}
