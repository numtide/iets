//! A read held below a directory: `builtins.wasm`'s symlink containment,
//! bound to what the read opens. The check resolves a path's links on its
//! text, then the read goes from the root along the path it resolved, so a
//! link that appears in between fails the read instead of leading it out.

#[cfg(any(unix, windows))]
use std::path::PathBuf;

/// The directory a read stays below, and the path from there that the
/// containment check resolved, none of its components a link. An empty
/// path is the root itself, whose own links decide what the root is.
#[cfg(any(unix, windows))]
pub(crate) struct Beneath {
    root: PathBuf,
    rel: Vec<u8>,
}

/// WASI runs no `builtins.wasm`, so no read there is held below a root.
#[cfg(not(any(unix, windows)))]
pub(crate) enum Beneath {}

#[cfg(any(unix, windows))]
impl Beneath {
    pub(crate) fn new(root: PathBuf, rel: Vec<u8>) -> Beneath {
        Beneath { root, rel }
    }

    fn names(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        self.rel.split(|&b| b == b'/').filter(|c| !c.is_empty())
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::OsStr;
    use std::fs::{self, File};
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;

    use rustix::fs::{AtFlags, Dir, FileType as Raw, Mode, OFlags, open, openat, statat};
    use rustix::io::Errno;

    use super::Beneath;
    use crate::store::nar::FileType;
    use crate::sys;

    /// Opens a directory only to look names up in it, where the kernel can.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    const LOOKUP: OFlags = OFlags::PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    const LOOKUP: OFlags = OFlags::RDONLY;

    impl Beneath {
        /// The directory that holds the last component, reached from the
        /// root with no link below it followed, and that component.
        fn parent(&self) -> io::Result<(OwnedFd, &OsStr)> {
            let flags = LOOKUP | OFlags::DIRECTORY | OFlags::CLOEXEC;
            let mut dir = open(self.root.as_path(), flags, Mode::empty())?;
            let mut names = self.names();
            let last = names.next_back().ok_or(Errno::INVAL)?;
            for name in names {
                dir = step(&dir, OsStr::from_bytes(name), LOOKUP)?;
            }
            Ok((dir, OsStr::from_bytes(last)))
        }

        /// The entry's type, or with `follow` the type of what a read of it
        /// reaches: a final link fails that, as the check resolved them all.
        pub(crate) fn stat(&self, follow: bool) -> io::Result<FileType> {
            if self.rel.is_empty() {
                let meta = match follow {
                    true => fs::metadata(&self.root),
                    false => fs::symlink_metadata(&self.root),
                }?;
                return Ok(FileType::of(meta.file_type()));
            }
            let (dir, name) = self.parent()?;
            let t = Raw::from_raw_mode(statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
            if follow && t == Raw::Symlink {
                return Err(Errno::LOOP.into());
            }
            Ok(kind(t))
        }

        /// The file, opened without following a final link or waiting for a
        /// FIFO writer.
        pub(crate) fn open_file(&self) -> io::Result<File> {
            if self.rel.is_empty() {
                return sys::fs::open_nonblocking(&self.root);
            }
            let (dir, name) = self.parent()?;
            let flags = OFlags::RDONLY
                | OFlags::NONBLOCK
                | OFlags::NOCTTY
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC;
            Ok(File::from(openat(&dir, name, flags, Mode::empty())?))
        }

        /// The directory's entries, listed from the descriptor the walk opened.
        pub(crate) fn read_dir(&self) -> io::Result<ReadDir> {
            let dir = if self.rel.is_empty() {
                let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
                open(self.root.as_path(), flags, Mode::empty())?
            } else {
                let (parent, name) = self.parent()?;
                step(&parent, name, OFlags::RDONLY)?
            };
            Ok(ReadDir {
                entries: Dir::read_from(&dir)?,
                dir,
            })
        }
    }

    /// `name` in `dir` as a directory. A link fails with `ELOOP`, which
    /// `O_PATH` would report as `ENOTDIR`, a missing directory.
    fn step(dir: &OwnedFd, name: &OsStr, access: OFlags) -> io::Result<OwnedFd> {
        let flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        openat(dir, name, flags, Mode::empty()).map_err(|e| {
            let link = e == Errno::NOTDIR
                && statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
                    .is_ok_and(|st| Raw::from_raw_mode(st.st_mode) == Raw::Symlink);
            match link {
                true => Errno::LOOP.into(),
                false => e.into(),
            }
        })
    }

    fn kind(t: Raw) -> FileType {
        match t {
            Raw::RegularFile => FileType::Regular,
            Raw::Directory => FileType::Directory,
            Raw::Symlink => FileType::Symlink,
            _ => FileType::Unknown,
        }
    }

    /// A directory's entries but `.` and `..`, each with its type.
    pub(crate) struct ReadDir {
        entries: Dir,
        dir: OwnedFd,
    }

    impl Iterator for ReadDir {
        type Item = io::Result<(Vec<u8>, FileType)>;

        fn next(&mut self) -> Option<Self::Item> {
            loop {
                let e = match self.entries.next()? {
                    Ok(e) => e,
                    Err(e) => return Some(Err(e.into())),
                };
                let name = e.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                // a file system that leaves the type out is asked, as `std` asks
                let t = match e.file_type() {
                    Raw::Unknown => match statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(st) => Raw::from_raw_mode(st.st_mode),
                        Err(e) => return Some(Err(e.into())),
                    },
                    t => t,
                };
                return Some(Ok((name.to_bytes().to_vec(), kind(t))));
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };

    use super::Beneath;
    use crate::store::nar::FileType;
    use crate::sys::{OsStrExt, OsStringExt};

    impl Beneath {
        fn path(&self) -> PathBuf {
            let mut p = self.root.clone();
            for name in self.names() {
                p.push(OsStr::from_bytes(name));
            }
            p
        }

        /// Where `f` was opened, when that is below the root: the kernel
        /// followed every link on the way there.
        fn below(&self, f: &File) -> io::Result<PathBuf> {
            let at = final_path(f)?;
            if self.rel.is_empty() || at.starts_with(fs::canonicalize(&self.root)?) {
                return Ok(at);
            }
            Err(io::Error::other("a link led the read out of its root"))
        }

        /// The entry's type, or with `follow` the type of what it leads to.
        pub(crate) fn stat(&self, follow: bool) -> io::Result<FileType> {
            let flags = match follow {
                true => 0,
                false => FILE_FLAG_OPEN_REPARSE_POINT,
            };
            let all = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
            let f = attributes(&self.path(), flags, all)?;
            self.below(&f)?;
            Ok(FileType::of(f.metadata()?.file_type()))
        }

        pub(crate) fn open_file(&self) -> io::Result<File> {
            let f = File::open(self.path())?;
            self.below(&f)?;
            Ok(f)
        }

        /// Without `FILE_SHARE_DELETE`, no one renames the directory, or one
        /// above it, while the listing holds it open.
        pub(crate) fn read_dir(&self) -> io::Result<ReadDir> {
            let pin = attributes(&self.path(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
            let at = self.below(&pin)?;
            Ok(ReadDir {
                entries: fs::read_dir(at)?,
                _pin: pin,
            })
        }
    }

    fn attributes(p: &Path, flags: u32, share: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(share)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | flags)
            .open(p)
    }

    fn final_path(f: &File) -> io::Result<PathBuf> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: the handle is open and `buf` holds `buf.len()` units.
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    f.as_raw_handle(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            } as usize;
            if n == 0 {
                return Err(io::Error::last_os_error());
            }
            // a short buffer gets the length it needs, with its NUL
            if n < buf.len() {
                buf.truncate(n);
                return Ok(PathBuf::from(OsString::from_wide(&buf)));
            }
            buf.resize(n, 0);
        }
    }

    /// A directory's entries, the directory held open.
    pub(crate) struct ReadDir {
        entries: fs::ReadDir,
        _pin: File,
    }

    impl Iterator for ReadDir {
        type Item = io::Result<(Vec<u8>, FileType)>;

        fn next(&mut self) -> Option<Self::Item> {
            let e = match self.entries.next()? {
                Ok(e) => e,
                Err(e) => return Some(Err(e)),
            };
            Some(
                e.file_type()
                    .map(|t| (e.file_name().into_vec(), FileType::of(t))),
            )
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::fs::File;
    use std::io;
    use std::iter::Empty;

    use super::Beneath;
    use crate::store::nar::FileType;

    pub(crate) type ReadDir = Empty<io::Result<(Vec<u8>, FileType)>>;

    impl Beneath {
        pub(crate) fn stat(&self, _follow: bool) -> io::Result<FileType> {
            match *self {}
        }

        pub(crate) fn open_file(&self) -> io::Result<File> {
            match *self {}
        }

        pub(crate) fn read_dir(&self) -> io::Result<ReadDir> {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::io;
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::Beneath;
    use crate::store::nar::FileType;

    fn at(dir: &TempDir, rel: &str) -> Beneath {
        Beneath::new(dir.path().to_path_buf(), rel.as_bytes().to_vec())
    }

    #[test]
    fn a_read_below_the_root_reaches_the_file_and_lists_the_directory() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/f"), b"bytes").unwrap();

        let mut got = String::new();
        let mut f = at(&dir, "a/f").open_file().unwrap();
        f.read_to_string(&mut got).unwrap();
        assert_eq!(got, "bytes");
        assert_eq!(at(&dir, "a/f").stat(true).unwrap(), FileType::Regular);
        assert_eq!(at(&dir, "a").stat(false).unwrap(), FileType::Directory);
        let names: Vec<_> = at(&dir, "a")
            .read_dir()
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(names, vec![(b"f".to_vec(), FileType::Regular)]);
        let root: Vec<_> = at(&dir, "")
            .read_dir()
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(root, vec![(b"a".to_vec(), FileType::Directory)]);
        assert!(at(&dir, "a/missing").open_file().is_err());
    }

    /// The check resolved every link below the root, so one the read meets
    /// appeared since: the read fails, wherever the link leads.
    #[cfg(unix)]
    #[test]
    fn a_link_below_the_root_fails_the_read_it_is_on() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/f"), b"bytes").unwrap();
        symlink("a", dir.path().join("in")).unwrap();
        symlink("a/f", dir.path().join("file")).unwrap();
        let loops = |e: io::Error| e.raw_os_error() == Some(libc::ELOOP);

        assert!(at(&dir, "in/f").open_file().is_err_and(loops));
        assert!(at(&dir, "in/f").stat(false).is_err_and(loops));
        assert!(at(&dir, "in").read_dir().is_err_and(loops));
        assert!(at(&dir, "file").open_file().is_err_and(loops));
        assert!(at(&dir, "file").stat(true).is_err_and(loops));
        assert_eq!(at(&dir, "file").stat(false).unwrap(), FileType::Symlink);
    }
}
