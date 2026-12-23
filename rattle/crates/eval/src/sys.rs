//! A thin layer over the crate `native` and the file system.

use std::io::{Error, ErrorKind, Read, Result};
use std::mem::MaybeUninit;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use native::files::{AFTER, HERE};

use crate::word::BASE;

/// The operand stack, the code, the objects, then the thunks. All of the first two parts has addresses of 32 bits.
pub const STACK_BYTES: usize = 64 << 20;
pub const CODE_START: usize = BASE + STACK_BYTES;
pub const CODE_BYTES: usize = 1 << 30;
/// The offset of the first object.
pub const OBJECT_START: usize = STACK_BYTES + CODE_BYTES;
/// The offset of the first thunk. A word says how far a thunk is from `BASE`, so a small heap has the same offset.
pub const THUNK_START: usize = 16 << 30;
/// An access here ends the process with a text, so the hot paths need no check of their own.
const GUARD_BYTES: usize = 64 << 20;
const STACK_GUARD_BYTES: usize = 2 << 20;
const CONTROL_BYTES: usize = 64 << 20;

/// The text and the exit status of Nix when its own stack is full.
const STACK_TEXT: &str = "error: stack overflow (possible infinite recursion)\n";
const HEAP_TEXT: &str = "error: evaluator heap is full\n";

/// The largest allocation that cannot jump over a guard.
pub const LARGE_WORDS: usize = GUARD_BYTES / 4;

/// A limited address space has this for the areas with a fixed size, for the program and for `malloc`.
const FIXED_BYTES: usize = 3 << 29;
/// With this much more, each table and the native stack get the room that they want.
const ENOUGH_BYTES: usize = 13 << 29;

/// How much room an area wants, and which part of a limited address space it can have. The tables of `code.rs` and the
/// native stack need the rest.
struct Room {
    bytes: usize,
    share: usize,
}

const OBJECTS: Room = Room { bytes: THUNK_START - OBJECT_START, share: 5 };
const THUNKS: Room = Room { bytes: 8 << 30, share: 10 };
const TEXTS: Room = Room { bytes: if cfg!(miri) { 16 << 20 } else { 8 << 30 }, share: 8 };

impl Room {
    /// Reserves `before` bytes at `at`, or anywhere if that is 0, and then as much of the room as the system gives. Returns
    /// the address and the bytes of the room.
    fn reserve(&self, at: usize, before: usize) -> Result<(usize, usize)> {
        let limit = free_bytes().unwrap_or(usize::MAX) / self.share;
        let least = self.bytes / 64;
        let mut bytes = self.bytes;
        while bytes > limit && bytes > least {
            bytes /= 2;
        }
        loop {
            match memory::reserve(at, before + bytes, true) {
                Ok(start) => return Ok((start.addr(), bytes)),
                Err(error) if bytes <= least => return Err(error),
                Err(_) => bytes /= 2,
            }
        }
    }
}

/// The value of `ulimit -v` in bytes, without the fixed part.
fn free_bytes() -> Option<usize> {
    static LIMIT: OnceLock<Option<usize>> = OnceLock::new();
    LIMIT.get_or_init(address_limit).map(|limit| limit.saturating_sub(FIXED_BYTES))
}

fn address_limit() -> Option<usize> {
    if cfg!(miri) {
        return None;
    }
    let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
    let line = limits.lines().find_map(|line| line.strip_prefix("Max address space"))?;
    line.split_whitespace().next()?.parse().ok()
}

/// How many of the `bytes` for a table or a stack fit. They are at most 1 GiB.
pub fn room_for(bytes: usize) -> usize {
    free_bytes().map_or(bytes, |free| bytes * free.min(ENOUGH_BYTES) / ENOUGH_BYTES)
}

static IN_USE: AtomicBool = AtomicBool::new(false);

/// The memory of one heap. The address is fixed, so a process has one at a time.
pub struct Region {
    areas: Areas,
}

#[derive(Clone, Copy)]
struct Areas {
    /// The address of the control stack.
    control: usize,
    /// The bytes for objects and for thunks, without the guards.
    objects: usize,
    thunks: usize,
}

impl Region {
    pub fn new() -> Result<Region> {
        // The areas stay reserved for the next evaluator, and an error stays, too.
        static AREAS: OnceLock<std::result::Result<Areas, i32>> = OnceLock::new();
        if IN_USE.swap(true, Ordering::AcqRel) {
            return Err(Error::other("another evaluator uses the heap"));
        }
        let areas = AREAS.get_or_init(|| reserve_areas().map_err(|error| error.raw_os_error().unwrap_or(0)));
        areas.map(|areas| Region { areas }).map_err(Error::from_raw_os_error)
    }

    pub fn control_stack(&self) -> *mut u8 {
        pointer(self.areas.control)
    }

    /// The address after the last object that fits.
    pub fn object_end(&self) -> usize {
        BASE + OBJECT_START + self.areas.objects
    }

    /// The address after the last thunk that fits.
    pub fn thunk_end(&self) -> usize {
        BASE + THUNK_START + self.areas.thunks
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // Guards stay as they are: only the pages between them are given back.
        let parts = [
            (self.areas.control, CONTROL_BYTES - STACK_GUARD_BYTES),
            (BASE, STACK_BYTES - STACK_GUARD_BYTES),
            (CODE_START, CODE_BYTES + self.areas.objects),
            (BASE + THUNK_START, self.areas.thunks),
        ];
        for (at, bytes) in parts {
            unsafe { memory::discard(at, bytes) }.expect("madvise");
        }
        IN_USE.store(false, Ordering::Release);
    }
}

fn reserve_areas() -> Result<Areas> {
    let control = memory::reserve(0, CONTROL_BYTES, false)?.addr();
    memory::reserve(BASE, STACK_BYTES, false)?;
    let (_, objects) = OBJECTS.reserve(CODE_START, CODE_BYTES)?;
    let (_, thunks) = THUNKS.reserve(BASE + THUNK_START, 0)?;
    let areas = Areas { control, objects: objects - GUARD_BYTES, thunks: thunks - GUARD_BYTES };
    guard(control + CONTROL_BYTES - STACK_GUARD_BYTES, STACK_GUARD_BYTES, STACK_TEXT)?;
    guard(BASE + STACK_BYTES - STACK_GUARD_BYTES, STACK_GUARD_BYTES, STACK_TEXT)?;
    guard(BASE + OBJECT_START + areas.objects, GUARD_BYTES, HEAP_TEXT)?;
    guard(BASE + THUNK_START + areas.thunks, GUARD_BYTES, HEAP_TEXT)?;
    Ok(areas)
}

fn guard(at: usize, bytes: usize, text: &'static str) -> Result<()> {
    if cfg!(test) {
        // There is room for 8 guards, and one test process can make many heaps.
        return unsafe { memory::protect(at, bytes) };
    }
    unsafe { native::fault::guard(std::ptr::without_provenance(at), bytes, text) }
}

#[cfg(not(miri))]
mod memory {
    use native::vm;
    use std::io::Result;
    use std::ptr::without_provenance;

    pub use vm::reserve;

    pub unsafe fn discard(at: usize, bytes: usize) -> Result<()> {
        unsafe { vm::discard(without_provenance(at), bytes) }
    }

    pub unsafe fn protect(at: usize, bytes: usize) -> Result<()> {
        unsafe { vm::protect(without_provenance(at), bytes) }
    }
}

/// Miri has no `mmap`. Its first addresses are low, so one large allocation has the fixed address of the heap inside.
#[cfg(miri)]
mod memory {
    use super::{BASE, THUNK_START, THUNKS};
    use std::alloc::{Layout, alloc};
    use std::io::Result;
    use std::sync::Once;

    pub fn reserve(at: usize, bytes: usize, _huge_pages: bool) -> Result<*mut u8> {
        static HEAP: Once = Once::new();
        HEAP.call_once(|| assert!(allocate(BASE + THUNK_START + THUNKS.bytes) <= BASE));
        Ok(std::ptr::with_exposed_provenance_mut(if at == 0 { allocate(bytes) } else { at }))
    }

    // With a larger alignment than 16, Miri writes zeros to all of these gigabytes.
    fn allocate(bytes: usize) -> usize {
        unsafe { alloc(Layout::from_size_align(bytes, 16).unwrap()) }.expose_provenance()
    }

    pub unsafe fn discard(_at: usize, _bytes: usize) -> Result<()> {
        Ok(())
    }

    pub unsafe fn protect(_at: usize, _bytes: usize) -> Result<()> {
        Ok(())
    }
}

/// A pointer to an address of a region. All numbers become pointers here: Rattle cannot see through a cast from a number, and
/// rustc needs one, because it knows nothing of the region.
#[inline(always)]
pub(crate) fn pointer(address: usize) -> *mut u8 {
    #[cfg(feature = "rattle")]
    return std::ptr::without_provenance_mut(address);
    #[cfg(not(feature = "rattle"))]
    return address as *mut u8;
}

/// Ends the process, because a table with a fixed size is full. No `tryEval` can catch this.
#[cold]
pub fn exit_full(what: &str) -> ! {
    eprintln!("error: evaluator {what} is full");
    std::process::exit(1)
}

/// Takes the memory for all pages of this part at once.
pub fn populate(at: *const u8, bytes: usize) {
    if cfg!(not(miri)) && bytes >= 8 << 10 {
        native::vm::populate(at, bytes);
    }
}

/// Gives the whole pages of this part back to the system. They stay usable.
pub fn give_back<T>(unused: &mut [MaybeUninit<T>]) {
    let (start, bytes) = (unused.as_ptr().addr(), unused.len() * size_of::<T>());
    let first = start.next_multiple_of(4096);
    let end = (start + bytes) / 4096 * 4096;
    if first < end && bytes >= 64 << 10 {
        // Nothing reads what was there. If the system refuses, the pages stay.
        let _ = unsafe { memory::discard(first, end - first) };
    }
}

/// Texts that stay for the rest of the process. Each one has `AFTER` readable bytes after its end.
pub struct Texts {
    start: usize,
    next: usize,
    end: usize,
}

/// Files up to this size are read, because a map of a small file costs more than its copy.
const LARGE_FILE: usize = 128 << 10;
/// The places in a source have 32 bits, and Nix cannot read such a source, too.
pub const MAX_SOURCE: usize = 1 << 31;
/// `mtimeStore` in N/../libstore/posix-fs-canonicalise.cc.
const STORE_TIME: i64 = 1;
/// A copy by the kernel to such an address is fast.
const TEXT_ALIGN: usize = 64;

impl Texts {
    pub fn new() -> Result<Texts> {
        let (start, bytes) = TEXTS.reserve(0, 0)?;
        Ok(Texts { start, next: start, end: start + bytes })
    }

    pub fn bytes(&self) -> usize {
        self.next - self.start
    }

    fn room(&mut self, bytes: usize) -> &'static mut [u8] {
        if self.end - self.next < bytes + AFTER {
            exit_full("text area");
        }
        // The region is never given back, and `advance` keeps the next caller away from these bytes.
        unsafe { std::slice::from_raw_parts_mut(pointer(self.next), bytes) }
    }

    fn advance(&mut self, bytes: usize) {
        self.next += (bytes + AFTER).next_multiple_of(TEXT_ALIGN);
    }

    /// Reads a file, or maps a large one if `stays` says that nobody changes it while the process runs. It also tells whether
    /// the file has the time that Nix gives to each file in its store.
    pub fn read(&mut self, path: &[u8], stays: bool) -> Result<(&'static [u8], bool)> {
        let mut limit = LARGE_FILE;
        loop {
            let room = self.room(limit);
            let (size, changed) = native::files::read_with_time(HERE, path, room)?;
            let is_stored = changed == STORE_TIME;
            if size <= limit {
                self.advance(size);
                return Ok((&room[..size], is_stored));
            }
            if size > MAX_SOURCE {
                return Err(ErrorKind::FileTooLarge.into());
            }
            if stays {
                return Ok((unsafe { native::files::map(HERE, path) }?, is_stored));
            }
            limit = size;
        }
    }

    /// Whether `read` mapped the file of this text.
    pub fn is_mapped(&self, text: &[u8]) -> bool {
        text.len() > LARGE_FILE && !(self.start..self.next).contains(&text.as_ptr().addr())
    }

    pub fn keep(&mut self, text: &[u8]) -> &'static [u8] {
        let room = self.room(text.len());
        room.copy_from_slice(text);
        self.advance(text.len());
        room
    }
}

/// Takes the pages of a mapped file from this process. The next access gets them again from the file cache of the system.
pub fn drop_pages(mapped: &'static [u8]) {
    let first = mapped.as_ptr().addr();
    let _ = unsafe { memory::discard(first, mapped.len()) };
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

const O_NONBLOCK: i32 = 0o4000;
const EISDIR: i32 = 21;

/// A file as Nix reads its sources: the size in its status counts. This is 0 for a file in `/proc`. A file that is not regular
/// gives the error of a folder.
pub fn read_source(path: &[u8]) -> Result<Vec<u8>> {
    // The open of a pipe must not wait for a writer.
    let file = std::fs::File::options().read(true).custom_flags(O_NONBLOCK).open(path_of(path))?;
    let about = file.metadata()?;
    if !about.is_file() {
        return Err(Error::from_raw_os_error(EISDIR));
    }
    let mut text = Vec::new();
    text.try_reserve_exact(about.len() as usize + 1)?;
    file.take(about.len()).read_to_end(&mut text)?;
    if (text.len() as u64) < about.len() { Err(ErrorKind::UnexpectedEof.into()) } else { Ok(text) }
}

/// The text of an error without the number that Rust adds.
pub fn reason(error: &Error) -> String {
    let text = error.to_string();
    text.split(" (os error").next().unwrap_or_default().to_string()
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
