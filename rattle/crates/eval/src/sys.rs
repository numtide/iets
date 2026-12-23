//! A thin layer over the crate `native` and the file system.

use std::io::{Error, Result};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use native::files::{AFTER, HERE};

use crate::word::BASE;

/// The operand stack, the code, the objects, then the thunks. All of the first two parts has addresses of 32 bits.
pub const HEAP_BYTES: usize = 24 << 30;
pub const STACK_BYTES: usize = 64 << 20;
pub const CODE_START: usize = BASE + STACK_BYTES;
pub const CODE_BYTES: usize = 1 << 30;
/// The offset of the first object.
pub const OBJECT_START: usize = STACK_BYTES + CODE_BYTES;
/// The offset of the first thunk.
pub const OBJECT_BYTES: usize = 16 << 30;
/// An access here ends the process with a text, so the hot paths need no check of their own.
const GUARD_BYTES: usize = 64 << 20;
const STACK_GUARD_BYTES: usize = 2 << 20;
const CONTROL_BYTES: usize = 64 << 20;

/// The text and the exit status of Nix when its own stack is full.
const STACK_TEXT: &str = "error: stack overflow (possible infinite recursion)\n";
const HEAP_TEXT: &str = "error: evaluator heap is full\n";

/// The largest allocation that cannot jump over a guard.
pub const LARGE_WORDS: usize = GUARD_BYTES / 4;

static RESERVED: AtomicBool = AtomicBool::new(false);
static IN_USE: AtomicBool = AtomicBool::new(false);

/// The memory of one heap. The address is fixed, so a process has one at a time.
pub struct Region {
    control: *mut u8,
}

impl Region {
    pub fn new() -> Result<Region> {
        if IN_USE.swap(true, Ordering::AcqRel) {
            return Err(Error::other("another evaluator uses the heap"));
        }
        if !RESERVED.swap(true, Ordering::AcqRel) {
            reserve_heap()?;
        }
        let control = native::vm::reserve(0, CONTROL_BYTES, false)?;
        guard(control.addr() + CONTROL_BYTES - STACK_GUARD_BYTES, STACK_GUARD_BYTES, STACK_TEXT)?;
        Ok(Region { control })
    }

    pub fn control_stack(&self) -> *mut u8 {
        self.control
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // Guards stay as they are: only the pages between them are given back.
        let parts = [
            (BASE, STACK_BYTES - STACK_GUARD_BYTES),
            (CODE_START, OBJECT_BYTES - STACK_BYTES - GUARD_BYTES),
            (BASE + OBJECT_BYTES, HEAP_BYTES - OBJECT_BYTES - GUARD_BYTES),
        ];
        for (at, bytes) in parts {
            unsafe { native::vm::discard(std::ptr::without_provenance(at), bytes) }.expect("madvise");
        }
        IN_USE.store(false, Ordering::Release);
    }
}

fn reserve_heap() -> Result<()> {
    native::vm::reserve(BASE, STACK_BYTES, false)?;
    native::vm::reserve(BASE + STACK_BYTES, HEAP_BYTES - STACK_BYTES, true)?;
    guard(BASE + STACK_BYTES - STACK_GUARD_BYTES, STACK_GUARD_BYTES, STACK_TEXT)?;
    guard(BASE + OBJECT_BYTES - GUARD_BYTES, GUARD_BYTES, HEAP_TEXT)?;
    guard(BASE + HEAP_BYTES - GUARD_BYTES, GUARD_BYTES, HEAP_TEXT)
}

fn guard(at: usize, bytes: usize, text: &'static str) -> Result<()> {
    if cfg!(test) {
        // There is room for 8 guards, and one test process can make many heaps.
        return unsafe { native::vm::protect(std::ptr::without_provenance(at), bytes) };
    }
    unsafe { native::fault::guard(std::ptr::without_provenance(at), bytes, text) }
}

/// Ends the process, because a table with a fixed size is full. No `tryEval` can catch this.
#[cold]
pub fn exit_full(what: &str) -> ! {
    eprintln!("error: evaluator {what} is full");
    std::process::exit(1)
}

/// Texts that stay for the rest of the process. Each one has `AFTER` readable bytes after its end.
pub struct Texts {
    next: usize,
    end: usize,
}

const TEXT_BYTES: usize = 8 << 30;
/// Files up to this size are read, because a map of a small file costs more than its copy.
const LARGE_FILE: usize = 128 << 10;
/// A copy by the kernel to such an address is fast.
const TEXT_ALIGN: usize = 64;

impl Texts {
    pub fn new() -> Result<Texts> {
        let start = native::vm::reserve(0, TEXT_BYTES, true)?.addr();
        Ok(Texts { next: start, end: start + TEXT_BYTES })
    }

    fn room(&mut self, bytes: usize) -> &'static mut [u8] {
        if self.end - self.next < bytes + AFTER {
            exit_full("text area");
        }
        // The region is never given back, and `advance` keeps the next caller away from these bytes.
        unsafe { std::slice::from_raw_parts_mut(std::ptr::without_provenance_mut(self.next), bytes) }
    }

    fn advance(&mut self, bytes: usize) {
        self.next += (bytes + AFTER).next_multiple_of(TEXT_ALIGN);
    }

    /// Reads a small file, or maps a large one. Nobody may change the file while the process runs.
    pub fn read(&mut self, path: &[u8]) -> Result<&'static [u8]> {
        let room = self.room(LARGE_FILE);
        let size = native::files::read_into(HERE, path, room)?;
        if size > LARGE_FILE {
            return unsafe { native::files::map(HERE, path) };
        }
        self.advance(size);
        Ok(&room[..size])
    }

    pub fn keep(&mut self, text: &[u8]) -> &'static [u8] {
        let room = self.room(text.len());
        room.copy_from_slice(text);
        self.advance(text.len());
        room
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileKind {
    Regular { executable: bool },
    Dir,
    Link,
    Other,
}

fn path_of(path: &[u8]) -> &Path {
    Path::new(std::ffi::OsStr::from_bytes(path))
}

fn kind_of(meta: &std::fs::Metadata) -> FileKind {
    use std::os::unix::fs::PermissionsExt;
    let kind = meta.file_type();
    if kind.is_file() {
        FileKind::Regular { executable: meta.permissions().mode() & 0o100 != 0 }
    } else if kind.is_dir() {
        FileKind::Dir
    } else if kind.is_symlink() {
        FileKind::Link
    } else {
        FileKind::Other
    }
}

/// The kind of a file. It does not follow a link.
pub fn lstat(path: &[u8]) -> Result<FileKind> {
    std::fs::symlink_metadata(path_of(path)).map(|meta| kind_of(&meta))
}

/// The kind of a file, or of what a link leads to.
pub fn stat(path: &[u8]) -> Result<FileKind> {
    std::fs::metadata(path_of(path)).map(|meta| kind_of(&meta))
}

pub fn read_file(path: &[u8]) -> Result<Vec<u8>> {
    std::fs::read(path_of(path))
}

pub fn read_link(path: &[u8]) -> Result<Vec<u8>> {
    std::fs::read_link(path_of(path)).map(|target| target.into_os_string().into_vec())
}

/// The path without any link in it. It fails if there is no such file.
pub fn real_path(path: &[u8]) -> Result<Vec<u8>> {
    std::fs::canonicalize(path_of(path)).map(|path| path.into_os_string().into_vec())
}

/// The names in a folder with their kinds, in no order.
pub fn read_dir(path: &[u8]) -> Result<Vec<(Vec<u8>, FileKind)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path_of(path))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let kind = if kind.is_file() {
            FileKind::Regular { executable: false }
        } else if kind.is_dir() {
            FileKind::Dir
        } else if kind.is_symlink() {
            FileKind::Link
        } else {
            FileKind::Other
        };
        entries.push((entry.file_name().into_vec(), kind));
    }
    Ok(entries)
}

pub fn env(name: &[u8]) -> Option<Vec<u8>> {
    std::env::var_os(std::ffi::OsStr::from_bytes(name)).map(|value| value.into_vec())
}

pub fn current_dir() -> Result<Vec<u8>> {
    std::env::current_dir().map(|path| path.into_os_string().into_vec())
}

/// Seconds since 1970.
pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}
