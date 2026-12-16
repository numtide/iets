//! A read held below a directory: symlink containment bound to what the read
//! opens. The caller resolves a path's links on its text, then the read goes
//! along the resolved path from the directory that grants it, so a link that
//! appears in between fails the read instead of leading it out.

#[cfg(windows)]
use std::fs::FileType as StdFileType;
#[cfg(any(unix, windows))]
use std::path::{Path, PathBuf};

/// The kind of a file system object observed by [`Beneath`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Regular,
    Directory,
    Symlink,
    Other,
}

#[cfg(windows)]
impl EntryKind {
    fn of(t: StdFileType) -> Self {
        if t.is_file() {
            Self::Regular
        } else if t.is_dir() {
            Self::Directory
        } else if t.is_symlink() {
            Self::Symlink
        } else {
            Self::Other
        }
    }
}

/// The directory a read starts from. The links above it are followed.
#[cfg(any(unix, windows))]
#[derive(Clone, Debug)]
pub enum ReadBase {
    /// The place of a source tree, which no check resolved: a link there is
    /// followed.
    Tree(PathBuf),
    /// The directory that grants the read. The check resolved its last
    /// component, so a link there appeared since and fails the read.
    Checked(PathBuf),
}

#[cfg(any(unix, windows))]
impl ReadBase {
    fn path(&self) -> &Path {
        match self {
            Self::Tree(p) | Self::Checked(p) => p,
        }
    }
}

#[cfg(any(unix, windows))]
fn names(rel: &[u8]) -> impl Iterator<Item = &[u8]> {
    rel.split(|&b| b == b'/').filter(|c| !c.is_empty())
}

#[cfg(any(unix, windows))]
pub use imp::RootDir;
pub use imp::{Beneath, ReadDir};

/// Fast check for whether a normalized absolute native `path` exists and
/// contains zero symlinks or magic links (so `canonicalize(path) == path`).
/// Returns `None` when the platform or kernel cannot answer in one call.
pub fn is_canonical_no_symlinks(path: &[u8]) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        imp::is_canonical_no_symlinks(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        None
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Arc;
    #[cfg(target_os = "linux")]
    use std::sync::atomic::{AtomicBool, Ordering};

    use rustix::fs::{AtFlags, CWD, Dir, FileType as Raw, Mode, OFlags, open, openat, statat};
    #[cfg(target_os = "linux")]
    use rustix::fs::{ResolveFlags, openat2};
    use rustix::io::Errno;

    use super::{EntryKind, ReadBase, names};
    use crate::errno;

    /// Opens a directory only to look names up in it, where the kernel can.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    const LOOKUP: OFlags = OFlags::PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    const LOOKUP: OFlags = OFlags::RDONLY;

    #[cfg(target_os = "linux")]
    static NO_OPENAT2: AtomicBool = AtomicBool::new(false);

    /// A root's directory, opened once and reused across many reads.
    pub struct RootDir {
        fd: OwnedFd,
    }

    impl RootDir {
        /// Opens the root, `rel` below `base`, for looking names up in it.
        pub fn open(base: &ReadBase, rel: &[u8]) -> io::Result<Self> {
            let dir = base.open(LOOKUP)?;
            let fd = if rel.is_empty() {
                dir
            } else {
                open_dir_beneath(dir.as_fd(), rel, LOOKUP)?
            };
            Ok(Self { fd })
        }
    }

    impl ReadBase {
        fn open(&self, access: OFlags) -> io::Result<OwnedFd> {
            match self {
                Self::Tree(p) => {
                    let flags = access | OFlags::DIRECTORY | OFlags::CLOEXEC;
                    Ok(open(p.as_path(), flags, Mode::empty())?)
                }
                Self::Checked(p) => step(CWD, p.as_os_str(), access),
            }
        }
    }

    enum Start {
        Base(ReadBase),
        Root(Arc<RootDir>),
    }

    /// Where a read starts, and the path from there that the check resolved,
    /// none of its components a link. An empty path is the start itself.
    pub struct Beneath {
        start: Start,
        rel: Vec<u8>,
    }

    enum DirFd<'a> {
        Borrowed(BorrowedFd<'a>),
        Owned(OwnedFd),
    }

    impl AsFd for DirFd<'_> {
        fn as_fd(&self) -> BorrowedFd<'_> {
            match self {
                Self::Borrowed(fd) => *fd,
                Self::Owned(fd) => fd.as_fd(),
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn is_normalized_abs(path: &[u8]) -> bool {
        if path == b"/" {
            return true;
        }
        let Some(rest) = path.strip_prefix(b"/") else {
            return false;
        };
        !rest.is_empty()
            && rest
                .split(|&b| b == b'/')
                .all(|seg| !seg.is_empty() && seg != b"." && seg != b"..")
    }

    #[cfg(target_os = "linux")]
    fn try_openat2(
        dir: BorrowedFd<'_>,
        path: &[u8],
        flags: OFlags,
        how: ResolveFlags,
    ) -> Option<Result<OwnedFd, Errno>> {
        if NO_OPENAT2.load(Ordering::Relaxed) {
            return None;
        }
        match openat2(dir, OsStr::from_bytes(path), flags, Mode::empty(), how) {
            Err(Errno::NOSYS | Errno::PERM | Errno::OPNOTSUPP) => {
                NO_OPENAT2.store(true, Ordering::Relaxed);
                None
            }
            res => Some(res),
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn is_canonical_no_symlinks(path: &[u8]) -> Option<bool> {
        if !is_normalized_abs(path) {
            return None;
        }
        // Omit `O_NOFOLLOW` so a trailing symlink is also rejected with `ELOOP`
        // by `RESOLVE_NO_SYMLINKS` instead of being opened as an `O_PATH` fd.
        let flags = OFlags::PATH | OFlags::CLOEXEC;
        let how = ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
        match try_openat2(CWD, path, flags, how)? {
            Ok(_) => Some(true),
            Err(Errno::LOOP | Errno::NOENT | Errno::NOTDIR) => Some(false),
            Err(_) => None,
        }
    }

    impl Beneath {
        /// The entry `rel` below the root that is at `root` below `base`.
        pub fn new(base: ReadBase, root: &[u8], rel: &[u8]) -> Self {
            let mut path = root.to_vec();
            if !root.is_empty() && !rel.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(rel);
            Self {
                start: Start::Base(base),
                rel: path,
            }
        }

        pub fn from_root(root: Arc<RootDir>, rel: Vec<u8>) -> Self {
            Self {
                start: Start::Root(root),
                rel,
            }
        }

        fn start(&self) -> io::Result<DirFd<'_>> {
            match &self.start {
                Start::Base(b) => b.open(LOOKUP).map(DirFd::Owned),
                Start::Root(r) => Ok(DirFd::Borrowed(r.fd.as_fd())),
            }
        }

        /// The directory that holds the last component, reached with no link
        /// followed, and that component. The base itself is named by its path.
        fn parent(&self) -> io::Result<(DirFd<'_>, &OsStr)> {
            let mut parts = self.rel.rsplitn(2, |&b| b == b'/');
            let last = parts.next().unwrap_or_default();
            if last.is_empty() {
                return Ok(match &self.start {
                    Start::Base(b) => (DirFd::Borrowed(CWD), b.path().as_os_str()),
                    Start::Root(r) => (DirFd::Borrowed(r.fd.as_fd()), OsStr::new(".")),
                });
            }
            let start = self.start()?;
            let dir = match parts.next() {
                Some(rel) => DirFd::Owned(open_dir_beneath(start.as_fd(), rel, LOOKUP)?),
                None => start,
            };
            Ok((dir, OsStr::from_bytes(last)))
        }

        /// The entry's type, or with `follow` the type of what a read of it
        /// reaches: a final link fails that, as the check resolved them all.
        pub fn stat(&self, follow: bool) -> io::Result<EntryKind> {
            let (dir, name) = self.parent()?;
            let t = Raw::from_raw_mode(statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
            if follow && t == Raw::Symlink {
                return Err(Errno::LOOP.into());
            }
            Ok(kind(t))
        }

        /// Opens a regular file in one walk without following a final link,
        /// opening a device, or waiting for a FIFO writer.
        pub fn open_regular(&self) -> io::Result<File> {
            let (dir, name) = self.parent()?;
            let t = Raw::from_raw_mode(statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
            match t {
                Raw::RegularFile => {}
                Raw::Symlink => return Err(Errno::LOOP.into()),
                _ => return Err(errno::is_a_directory()),
            }
            let flags = OFlags::RDONLY
                | OFlags::NONBLOCK
                | OFlags::NOCTTY
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC;
            Ok(File::from(openat(&dir, name, flags, Mode::empty())?))
        }

        /// The directory's entries, listed from the descriptor the walk opened.
        pub fn read_dir(&self) -> io::Result<ReadDir> {
            let dir = if self.rel.is_empty() {
                match &self.start {
                    Start::Base(b) => b.open(OFlags::RDONLY)?,
                    Start::Root(r) => step(r.fd.as_fd(), OsStr::new("."), OFlags::RDONLY)?,
                }
            } else {
                let start = self.start()?;
                open_dir_beneath(start.as_fd(), &self.rel, OFlags::RDONLY)?
            };
            Ok(ReadDir {
                entries: Dir::new(dir)?,
            })
        }
    }

    /// Walks `rel` below `root` without following any symlink, using
    /// `openat2` in one syscall on Linux when available.
    fn open_dir_beneath(
        root: BorrowedFd<'_>,
        rel: &[u8],
        final_access: OFlags,
    ) -> io::Result<OwnedFd> {
        #[cfg(target_os = "linux")]
        {
            // Omit `O_NOFOLLOW` so `RESOLVE_NO_SYMLINKS` reports a trailing
            // symlink as `ELOOP` directly instead of `O_PATH`'s `ENOTDIR`.
            let flags = final_access | OFlags::DIRECTORY | OFlags::CLOEXEC;
            let how =
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
            match try_openat2(root, rel, flags, how) {
                Some(Ok(fd)) => return Ok(fd),
                // `EAGAIN` happens under a concurrent rename or mount.
                Some(Err(Errno::AGAIN)) | None => {}
                Some(Err(e)) => return Err(e.into()),
            }
        }
        let mut names = names(rel).peekable();
        let mut cur: Option<OwnedFd> = None;
        while let Some(name) = names.next() {
            let access = if names.peek().is_none() {
                final_access
            } else {
                LOOKUP
            };
            let base = cur.as_ref().map_or(root, OwnedFd::as_fd);
            cur = Some(step(base, OsStr::from_bytes(name), access)?);
        }
        cur.ok_or_else(|| Errno::INVAL.into())
    }

    /// `name` in `dir` as a directory. A link fails with `ELOOP`, which
    /// `O_PATH` would report as `ENOTDIR`, a missing directory.
    fn step(dir: BorrowedFd<'_>, name: &OsStr, access: OFlags) -> io::Result<OwnedFd> {
        let flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        openat(dir, name, flags, Mode::empty()).map_err(|e| {
            let link = e == Errno::NOTDIR
                && statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
                    .is_ok_and(|st| Raw::from_raw_mode(st.st_mode) == Raw::Symlink);
            if link { Errno::LOOP.into() } else { e.into() }
        })
    }

    fn kind(t: Raw) -> EntryKind {
        match t {
            Raw::RegularFile => EntryKind::Regular,
            Raw::Directory => EntryKind::Directory,
            Raw::Symlink => EntryKind::Symlink,
            _ => EntryKind::Other,
        }
    }

    /// A directory's entries except `.` and `..`, each with its type.
    pub struct ReadDir {
        entries: Dir,
    }

    impl Iterator for ReadDir {
        type Item = io::Result<(Vec<u8>, EntryKind)>;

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
                    Raw::Unknown => {
                        let st = self
                            .entries
                            .fd()
                            .and_then(|fd| statat(fd, name, AtFlags::SYMLINK_NOFOLLOW));
                        match st {
                            Ok(st) => Raw::from_raw_mode(st.st_mode),
                            Err(e) => return Some(Err(e.into())),
                        }
                    }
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
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::slice;
    use std::sync::Arc;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY,
        FILE_NAME_NORMALIZED, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
        FileFullDirectoryInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
        VOLUME_NAME_DOS,
    };

    use super::{EntryKind, ReadBase, names};
    use crate::errno;
    use crate::fs::open_for_attributes;
    use crate::{OsStrExt, OsStringExt};

    /// A directory held open while something in it is read. Windows renames no
    /// directory that is open without `FILE_SHARE_DELETE`, or that has an open
    /// file below it, so `at` leads to this directory until the drop. Only an
    /// empty one can still become a junction, so what `at` leads to is checked.
    pub struct RootDir {
        at: PathBuf,
        held: File,
    }

    impl RootDir {
        /// Opens the root, `rel` below `base`.
        pub fn open(base: &ReadBase, rel: &[u8]) -> io::Result<Self> {
            let flags = match base {
                ReadBase::Tree(_) => 0,
                ReadBase::Checked(_) => FILE_FLAG_OPEN_REPARSE_POINT,
            };
            let base = Self::hold(base.path(), flags)?;
            if rel.is_empty() {
                return Ok(base);
            }
            let root = Self::hold(&base.join(rel), FILE_FLAG_OPEN_REPARSE_POINT)?;
            base.check_holds(&root.at)?;
            Ok(root)
        }

        /// Asks to list the directory, or to traverse it where only that is
        /// allowed. Windows ignores the share mode of a handle with neither
        /// right, such as one that is open for attributes only.
        fn hold(path: &Path, flags: u32) -> io::Result<Self> {
            let open = |access| {
                OpenOptions::new()
                    .access_mode(access)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | flags)
                    .open(path)
            };
            let held = match open(FILE_LIST_DIRECTORY) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => open(FILE_TRAVERSE)?,
                res => res?,
            };
            if held.metadata()?.file_type().is_symlink() {
                return Err(led_out());
            }
            Ok(Self {
                at: final_path(&held)?,
                held,
            })
        }

        fn join(&self, rel: &[u8]) -> PathBuf {
            let mut p = self.at.clone();
            for name in names(rel) {
                p.push(OsStr::from_bytes(name));
            }
            p
        }

        /// The kernel followed every link on the way to `at`.
        fn check_holds(&self, at: &Path) -> io::Result<()> {
            if at.starts_with(&self.at) {
                Ok(())
            } else {
                Err(led_out())
            }
        }

        fn stat(&self, path: &Path, follow: bool) -> io::Result<EntryKind> {
            let flags = if follow {
                0
            } else {
                FILE_FLAG_OPEN_REPARSE_POINT
            };
            let f = open_for_attributes(path, flags)?;
            self.check_holds(&final_path(&f)?)?;
            Ok(EntryKind::of(f.metadata()?.file_type()))
        }
    }

    fn led_out() -> io::Error {
        io::Error::other("a link led the read out of its root")
    }

    enum Start {
        Base(ReadBase, Vec<u8>),
        Root(Arc<RootDir>),
    }

    /// The entry `rel` below a root, along the path the check resolved.
    pub struct Beneath {
        start: Start,
        rel: Vec<u8>,
    }

    impl Beneath {
        /// The entry `rel` below the root that is at `root` below `base`.
        pub fn new(base: ReadBase, root: &[u8], rel: &[u8]) -> Self {
            Self {
                start: Start::Base(base, root.to_vec()),
                rel: rel.to_vec(),
            }
        }

        pub fn from_root(root: Arc<RootDir>, rel: Vec<u8>) -> Self {
            Self {
                start: Start::Root(root),
                rel,
            }
        }

        fn root(&self) -> io::Result<Arc<RootDir>> {
            match &self.start {
                Start::Base(base, root) => RootDir::open(base, root).map(Arc::new),
                Start::Root(root) => Ok(Arc::clone(root)),
            }
        }

        /// The entry's type, or with `follow` the type of what it leads to.
        pub fn stat(&self, follow: bool) -> io::Result<EntryKind> {
            // the root itself may be a link, which `root` would not open
            if let Start::Base(base, root) = &self.start
                && self.rel.is_empty()
                && !follow
            {
                if root.is_empty() {
                    let f = open_for_attributes(base.path(), FILE_FLAG_OPEN_REPARSE_POINT)?;
                    return Ok(EntryKind::of(f.metadata()?.file_type()));
                }
                let base = RootDir::open(base, b"")?;
                return base.stat(&base.join(root), false);
            }
            let root = self.root()?;
            root.stat(&root.join(&self.rel), follow)
        }

        /// Opens a regular file below the root, rejecting directories before
        /// `File::open` (which reports `PermissionDenied` on directories).
        pub fn open_regular(&self) -> io::Result<File> {
            let root = self.root()?;
            let path = root.join(&self.rel);
            if root.stat(&path, true)? != EntryKind::Regular {
                return Err(errno::is_a_directory());
            }
            let f = File::open(path)?;
            root.check_holds(&final_path(&f)?)?;
            Ok(f)
        }

        pub fn read_dir(&self) -> io::Result<ReadDir> {
            let root = self.root()?;
            let dir = RootDir::hold(&root.join(&self.rel), 0)?;
            root.check_holds(&dir.at)?;
            ReadDir::new(dir)
        }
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

    /// The entries of a directory, read through its handle, which a junction
    /// does not redirect.
    pub struct ReadDir {
        dir: RootDir,
        /// The records of the last call. Windows aligns them to 8 bytes.
        buf: Box<[u64; 1024]>,
        /// Where in `buf` the next record is, `None` at the end.
        at: Option<usize>,
    }

    impl ReadDir {
        fn new(dir: RootDir) -> io::Result<Self> {
            // which Windows calls an invalid parameter
            if !dir.held.metadata()?.is_dir() {
                return Err(errno::not_a_directory());
            }
            let mut listing = Self {
                dir,
                buf: Box::new([0; 1024]),
                at: None,
            };
            listing.fill()?;
            Ok(listing)
        }

        fn fill(&mut self) -> io::Result<()> {
            // SAFETY: the handle is open and `buf` has the size given.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.dir.held.as_raw_handle(),
                    FileFullDirectoryInfo,
                    self.buf.as_mut_ptr().cast(),
                    size_of_val(&*self.buf) as u32,
                )
            };
            self.at = (ok != 0).then_some(0);
            if ok != 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|c| c as u32) {
                // the root of an empty volume has not even a `.`
                Some(ERROR_NO_MORE_FILES | ERROR_FILE_NOT_FOUND) => Ok(()),
                _ => Err(e),
            }
        }

        /// The attributes and the name of the next entry.
        fn record(&mut self) -> io::Result<Option<(u32, OsString)>> {
            let Some(at) = self.at else {
                return Ok(None);
            };
            // SAFETY: `fill` left a chain of records in `buf`, each followed by
            // its name, and `at` is the offset of one.
            let (next, attributes, name) = unsafe {
                let r = self.buf.as_ptr().byte_add(at).cast::<FILE_FULL_DIR_INFO>();
                let units = (*r).FileNameLength as usize / size_of::<u16>();
                let name = slice::from_raw_parts((&raw const (*r).FileName).cast(), units);
                (
                    (*r).NextEntryOffset as usize,
                    (*r).FileAttributes,
                    OsString::from_wide(name),
                )
            };
            if next == 0 {
                self.fill()?;
            } else {
                self.at = Some(at + next);
            }
            Ok(Some((attributes, name)))
        }
    }

    impl Iterator for ReadDir {
        type Item = io::Result<(Vec<u8>, EntryKind)>;

        fn next(&mut self) -> Option<Self::Item> {
            let (attributes, name) = loop {
                match self.record().transpose()? {
                    Ok((_, name)) if name == "." || name == ".." => {}
                    Ok(entry) => break entry,
                    Err(e) => return Some(Err(e)),
                }
            };
            let kind = if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                // not every reparse point is a link
                self.dir.stat(&self.dir.at.join(&name), false)
            } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                Ok(EntryKind::Directory)
            } else {
                Ok(EntryKind::Regular)
            };
            Some(kind.map(|kind| (name.into_vec(), kind)))
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::fs::File;
    use std::io;
    use std::iter::Empty;

    use super::EntryKind;

    /// WASI runs no confined `builtins.wasm` reads.
    pub enum Beneath {}

    pub type ReadDir = Empty<io::Result<(Vec<u8>, EntryKind)>>;

    impl Beneath {
        pub fn stat(&self, _follow: bool) -> io::Result<EntryKind> {
            match *self {}
        }

        pub fn open_regular(&self) -> io::Result<File> {
            match *self {}
        }

        pub fn read_dir(&self) -> io::Result<ReadDir> {
            match *self {}
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::io;
    use std::io::Read;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::path::Path;
    #[cfg(windows)]
    use std::process::Command;
    #[cfg(windows)]
    use std::sync::Arc;

    use tempfile::TempDir;

    #[cfg(target_os = "linux")]
    use super::is_canonical_no_symlinks;
    use super::{Beneath, EntryKind, ReadBase, RootDir};

    fn at(dir: &TempDir, rel: &str) -> Beneath {
        let base = ReadBase::Checked(dir.path().to_path_buf());
        Beneath::new(base, b"", rel.as_bytes())
    }

    #[test]
    fn a_read_below_the_root_reaches_the_file_and_lists_the_directory() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/f"), b"bytes").unwrap();

        let mut got = String::new();
        let mut f = at(&dir, "a/f").open_regular().unwrap();
        f.read_to_string(&mut got).unwrap();
        assert_eq!(got, "bytes");
        assert_eq!(at(&dir, "a/f").stat(true).unwrap(), EntryKind::Regular);
        assert_eq!(at(&dir, "a").stat(false).unwrap(), EntryKind::Directory);
        let names: Vec<_> = at(&dir, "a")
            .read_dir()
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(names, vec![(b"f".to_vec(), EntryKind::Regular)]);
        let root: Vec<_> = at(&dir, "")
            .read_dir()
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(root, vec![(b"a".to_vec(), EntryKind::Directory)]);
        assert!(at(&dir, "a/missing").open_regular().is_err());
        assert!(at(&dir, "a").open_regular().is_err());
    }

    /// More entries than one call to the system returns.
    #[test]
    fn a_long_listing_is_complete() {
        let dir = TempDir::new().unwrap();
        let want: Vec<_> = (0..300).map(|i| format!("file-{i:03}")).collect();
        for name in &want {
            fs::write(dir.path().join(name), b"").unwrap();
        }
        let entries = at(&dir, "").read_dir().unwrap().map(Result::unwrap);
        let mut got: Vec<_> = entries
            .map(|(name, kind)| {
                assert_eq!(kind, EntryKind::Regular);
                String::from_utf8(name).unwrap()
            })
            .collect();
        got.sort();
        assert_eq!(got, want);
    }

    /// A root that became a link since the check fails too. A link above the
    /// base, which no check resolves, and one to a source tree are followed.
    #[cfg(unix)]
    #[test]
    fn a_root_that_became_a_link_fails_the_read() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::write(dir.path().join("a/b/f"), b"bytes").unwrap();
        symlink("a", dir.path().join("in")).unwrap();
        let checked = |rel: &str| ReadBase::Checked(dir.path().join(rel));
        let loops = |e: io::Error| e.raw_os_error() == Some(libc::ELOOP);

        for (base, root) in [("", "in/b"), ("", "in"), ("in", "b"), ("in", "")] {
            let (base, root) = (checked(base), root.as_bytes());
            assert!(RootDir::open(&base, root).is_err_and(loops));
            let read = Beneath::new(base, root, b"f").open_regular();
            assert!(read.is_err_and(loops));
        }
        for base in [checked("in/b"), ReadBase::Tree(dir.path().join("in/b"))] {
            RootDir::open(&base, b"").unwrap();
            Beneath::new(base, b"", b"f").open_regular().unwrap();
        }
        let tree = ReadBase::Tree(dir.path().join("in"));
        Beneath::new(tree, b"b", b"f").open_regular().unwrap();
    }

    #[cfg(windows)]
    fn run(c: &mut Command) {
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// Nor does a junction that replaced the base or the root lead a read out,
    /// and a root that is open can't be replaced.
    #[cfg(windows)]
    #[test]
    fn a_root_that_became_a_junction_fails_the_read() {
        let dir = TempDir::new().unwrap();
        for d in ["in/b", "out/b"] {
            fs::create_dir_all(dir.path().join(d)).unwrap();
            fs::write(dir.path().join(d).join("f"), b"bytes").unwrap();
        }
        let link = |at: &str, to: &str| {
            let paths = [dir.path().join(at), dir.path().join(to)];
            run(Command::new("cmd").args(["/C", "mklink", "/J"]).args(paths));
        };
        link("base", "out");
        link(r"in\root", r"out\b");
        let checked = |rel: &str| ReadBase::Checked(dir.path().join(rel));

        for (base, root) in [("base", ""), ("base", "b"), ("in", "root")] {
            let (base, root) = (checked(base), root.as_bytes());
            assert!(RootDir::open(&base, root).is_err());
            assert!(Beneath::new(base.clone(), root, b"f").stat(true).is_err());
            assert!(Beneath::new(base, root, b"").read_dir().is_err());
        }
        for (base, root) in [("base", ""), ("in", "root")] {
            let link = Beneath::new(checked(base), root.as_bytes(), b"");
            assert_eq!(link.stat(false).unwrap(), EntryKind::Symlink);
        }
        let listed = Beneath::new(checked("in"), b"", b"").read_dir().unwrap();
        let mut listed: Vec<_> = listed.map(Result::unwrap).collect();
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        let want = [("b", EntryKind::Directory), ("root", EntryKind::Symlink)];
        assert_eq!(listed, want.map(|(name, kind)| (name.into(), kind)));
        let root = Arc::new(RootDir::open(&checked("in"), b"b").unwrap());
        let moved = dir.path().join("moved");
        assert!(fs::rename(dir.path().join("in/b"), &moved).is_err());
        assert!(fs::rename(dir.path().join("in"), &moved).is_err());
        let read = Beneath::from_root(Arc::clone(&root), b"f".to_vec());
        read.open_regular().unwrap();
        drop((read, root));
        fs::rename(dir.path().join("in/b"), &moved).unwrap();
    }

    /// A directory that may be traversed but not listed leads to its files, and
    /// is held as firmly.
    #[cfg(windows)]
    #[test]
    fn a_root_that_denies_listing_still_reads_its_files() {
        let dir = TempDir::new().unwrap();
        let (root, moved) = (dir.path().join("in"), dir.path().join("moved"));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("f"), b"bytes").unwrap();
        let icacls = |at: &Path, args: [&str; 2]| run(Command::new("icacls").arg(at).args(args));
        icacls(&root, ["/deny", "*S-1-1-0:(RD)"]);

        let base = ReadBase::Checked(root.clone());
        assert!(Beneath::new(base.clone(), b"", b"").read_dir().is_err());
        let held = Arc::new(RootDir::open(&base, b"").unwrap());
        let read = Beneath::from_root(Arc::clone(&held), b"f".to_vec());
        read.open_regular().unwrap();
        assert!(fs::rename(&root, &moved).is_err());
        drop((read, held));
        fs::rename(&root, &moved).unwrap();

        icacls(&moved, ["/remove:d", "*S-1-1-0"]);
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

        assert!(at(&dir, "in/f").open_regular().is_err_and(loops));
        assert!(at(&dir, "in/f").stat(false).is_err_and(loops));
        assert!(at(&dir, "in").read_dir().is_err_and(loops));
        assert!(at(&dir, "file").open_regular().is_err_and(loops));
        assert!(at(&dir, "file").stat(true).is_err_and(loops));
        assert_eq!(at(&dir, "file").stat(false).unwrap(), EntryKind::Symlink);
        let root = Beneath::new(ReadBase::Checked(dir.path().join("file")), b"", b"");
        assert!(root.open_regular().is_err_and(loops));

        #[cfg(target_os = "linux")]
        {
            let base = fs::canonicalize(dir.path()).unwrap();
            let check = |rel: &str| is_canonical_no_symlinks(base.join(rel).as_os_str().as_bytes());
            if check("a/f").is_some() {
                assert_eq!(check("a/f"), Some(true));
                assert_eq!(check("a"), Some(true));
                assert_eq!(check("in"), Some(false));
                assert_eq!(check("in/f"), Some(false));
                assert_eq!(check("file"), Some(false));
                assert_eq!(check("missing"), Some(false));
                assert_eq!(is_canonical_no_symlinks(b"/"), Some(true));
                assert_eq!(is_canonical_no_symlinks(b"/a/../b"), None);
                assert_eq!(is_canonical_no_symlinks(b"/a//b"), None);
                assert_eq!(is_canonical_no_symlinks(b"rel"), None);
            }
        }
    }
}
