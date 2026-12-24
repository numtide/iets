//! A thin layer over the crate `native` and the file system.

use std::borrow::Cow;
use std::io::{Error, ErrorKind, Read, Result};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use native::files::{AFTER, HERE};
use native::host;

use crate::par::MAX_THREADS;
use crate::word::BASE;

/// The tables of `code.rs` that the run loop reads, at addresses of 31 bits below all other areas. The data of the program ends
/// at about `0x1070_0000`, because the allocator of Rattle has a table of 256 MB there.
const TABLES: usize = 0x1800_0000;
/// The distance between two of them, and how large each one can be.
const TABLE_STEP: usize = 1 << 28;
const TABLE_BYTES: [usize; 5] = [1 << 28, 1 << 28, 1 << 28, 1 << 28, 1 << 26];
const _: () = assert!(TABLES + 4 * TABLE_STEP + TABLE_BYTES[4] <= BASE);

/// The address and the room of each table.
fn table_areas() -> impl Iterator<Item = (usize, usize)> {
    (0..TABLE_BYTES.len()).map(|number| (TABLES + number * TABLE_STEP, room_for(TABLE_BYTES[number])))
}

/// The operand stack, the code, the objects, then the thunks. All of the first two parts has addresses of 32 bits.
pub const STACK_BYTES: usize = 64 << 20;
/// The operand stack of each helper thread, after the first one. Its control stack has this size, too.
const HELPER_STACK_BYTES: usize = 8 << 20;
const ALL_STACK_BYTES: usize = STACK_BYTES + (MAX_THREADS - 1) * HELPER_STACK_BYTES;
pub const CODE_START: usize = BASE + ALL_STACK_BYTES;
pub const CODE_BYTES: usize = 1 << 30;
/// The offset of the first object.
pub const OBJECT_START: usize = ALL_STACK_BYTES + CODE_BYTES;
/// The offset of the first thunk. A word says how far a thunk is from `BASE`, so a small heap has the same offset.
pub const THUNK_START: usize = 16 << 30;
/// An access here ends the process with a text, so the hot paths need no check of their own.
const GUARD_BYTES: usize = 64 << 20;
const STACK_GUARD_BYTES: usize = 2 << 20;
const HUGE_PAGE: usize = 2 << 20;
/// The first bytes of an area are in small pages. A small program with many threads uses only these.
const HUGE_FROM: usize = 4 << 20;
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
    /// How many percent of `most_bytes` it can have. Nixpkgs makes 2 bytes of objects for each byte of thunks.
    percent: usize,
}

const OBJECTS: Room = Room { bytes: THUNK_START - OBJECT_START, share: 5, percent: 80 };
const THUNKS: Room = Room { bytes: 8 << 30, share: 10, percent: 45 };
const TEXTS: Room = Room { bytes: if cfg!(miri) { 16 << 20 } else { 8 << 30 }, share: 8, percent: 100 };

/// See `limit_memory`.
static MOST_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Objects and thunks get about so many bytes, if this comes before the first evaluator of the process.
pub fn limit_memory(bytes: usize) {
    MOST_BYTES.store(bytes, Ordering::Relaxed);
}

impl Room {
    /// Reserves as much of the room as the system gives, at `at`, or anywhere if that is 0. Returns its address and its bytes.
    fn reserve(&self, at: usize) -> Result<(usize, usize)> {
        let limit = free_bytes().unwrap_or(usize::MAX) / self.share;
        let least = self.bytes / 64;
        let most = MOST_BYTES.load(Ordering::Relaxed) / 100 * self.percent;
        let mut bytes = self.bytes.min(most.max(least)) & !(HUGE_PAGE - 1);
        while bytes > limit && bytes > least {
            bytes /= 2;
        }
        loop {
            match memory::reserve(at, bytes, HUGE_FROM) {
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

/// Whether the address space has a limit. Then there is no room for the stacks of helper threads.
pub fn has_address_limit() -> bool {
    free_bytes().is_some()
}

static IN_USE: AtomicBool = AtomicBool::new(false);
/// The offsets of the next parts of the heap, for several threads.
static NEXT_OBJECTS: AtomicUsize = AtomicUsize::new(0);
static NEXT_THUNKS: AtomicUsize = AtomicUsize::new(0);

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
        NEXT_OBJECTS.store(0, Ordering::Relaxed);
        NEXT_THUNKS.store(0, Ordering::Relaxed);
        areas.map(|areas| Region { areas }).map_err(Error::from_raw_os_error)
    }

    /// The stacks of the main thread.
    pub fn stacks(&self) -> Stacks {
        Stacks { operands: BASE, operand_bytes: STACK_BYTES, control: self.areas.control, control_bytes: CONTROL_BYTES }
    }

    /// The bytes for objects and for thunks.
    pub fn rooms(&self) -> (usize, usize) {
        (self.areas.objects, self.areas.thunks)
    }
}

/// The stacks of one thread: addresses and bytes. After each one comes a guard, which counts here.
#[derive(Clone, Copy)]
pub struct Stacks {
    pub operands: usize,
    pub operand_bytes: usize,
    pub control: usize,
    pub control_bytes: usize,
}

/// The control stack of each helper.
static CONTROLS: [OnceLock<usize>; MAX_THREADS] = [const { OnceLock::new() }; MAX_THREADS];

impl Stacks {
    /// Those of helper `number`, which counts from 1. They stay for the next helper with this number.
    pub fn of_helper(number: u32) -> Result<Stacks> {
        let operands = BASE + STACK_BYTES + (number as usize - 1) * HELPER_STACK_BYTES;
        let known = &CONTROLS[number as usize];
        if known.get().is_none() {
            let control = memory::reserve(0, HELPER_STACK_BYTES, memory::SMALL_PAGES)?.addr();
            for start in [operands, control] {
                unsafe { memory::protect(start + HELPER_STACK_BYTES - STACK_GUARD_BYTES, STACK_GUARD_BYTES) }?;
            }
            let _ = known.set(control);
        }
        let control = *known.get().expect("a stack");
        Ok(Stacks { operands, operand_bytes: HELPER_STACK_BYTES, control, control_bytes: HELPER_STACK_BYTES })
    }
}

/// One of the two areas of the heap. With several threads, each one takes parts of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Objects,
    Thunks,
}

impl Part {
    /// What a thread takes at once.
    #[inline(always)]
    pub const fn step(self) -> usize {
        match self {
            Part::Objects => 64 << 20,
            Part::Thunks => 32 << 20,
        }
    }

    fn next(self) -> &'static AtomicUsize {
        match self {
            Part::Objects => &NEXT_OBJECTS,
            Part::Thunks => &NEXT_THUNKS,
        }
    }

    /// The bytes in the parts that threads took.
    pub fn taken(self) -> usize {
        self.next().load(Ordering::Relaxed)
    }

    /// The addresses of the start and the end of a new part, with at least so many bytes. `room` is for the whole area.
    pub fn take(self, least: usize, room: usize) -> Option<(usize, usize)> {
        let bytes = least.max(1).next_multiple_of(self.step());
        let mut start = self.taken();
        loop {
            let end = start.checked_add(bytes).filter(|&end| end <= room)?;
            match self.next().compare_exchange(start, end, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(now) => start = now,
            }
        }
        Some((self.first() + start, self.first() + start + bytes))
    }

    /// All that is left, for one thread that goes on alone.
    pub fn take_rest(self, room: usize) -> Option<(usize, usize)> {
        let start = self.next().swap(room, Ordering::Relaxed);
        (start < room).then_some((self.first() + start, self.first() + room))
    }

    /// Undoes `take_rest`. `next` is the address after the last object.
    pub fn give_rest(self, next: usize) {
        self.next().store((next - self.first()).next_multiple_of(64), Ordering::Relaxed);
    }

    fn first(self) -> usize {
        BASE + if self == Part::Objects { OBJECT_START } else { THUNK_START }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // Guards stay as they are: only the pages between them are given back.
        let parts = [
            (self.areas.control, CONTROL_BYTES - STACK_GUARD_BYTES),
            (BASE, STACK_BYTES - STACK_GUARD_BYTES),
            (BASE + STACK_BYTES, if has_address_limit() { 0 } else { ALL_STACK_BYTES - STACK_BYTES }),
            (CODE_START, CODE_BYTES + self.areas.objects),
            (BASE + THUNK_START, self.areas.thunks),
        ];
        for (at, bytes) in parts.into_iter().chain(table_areas()) {
            unsafe { memory::discard(at, bytes) }.expect("madvise");
        }
        IN_USE.store(false, Ordering::Release);
    }
}

fn reserve_areas() -> Result<Areas> {
    let control = memory::reserve(0, CONTROL_BYTES, memory::SMALL_PAGES)?.addr();
    for (at, bytes) in table_areas() {
        memory::reserve(at, bytes, memory::SMALL_PAGES)?;
    }
    memory::reserve(BASE, if has_address_limit() { STACK_BYTES } else { ALL_STACK_BYTES }, memory::SMALL_PAGES)?;
    memory::reserve(CODE_START, CODE_BYTES, HUGE_FROM)?;
    let (_, objects) = OBJECTS.reserve(BASE + OBJECT_START)?;
    let (_, thunks) = THUNKS.reserve(BASE + THUNK_START)?;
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

    pub use vm::{SMALL_PAGES, reserve};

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
    use super::{BASE, TABLES, THUNK_START, THUNKS};
    use std::alloc::{Layout, alloc};
    use std::io::Result;
    use std::sync::Once;

    pub const SMALL_PAGES: usize = usize::MAX;

    pub fn reserve(at: usize, bytes: usize, _huge_from: usize) -> Result<*mut u8> {
        static HEAP: Once = Once::new();
        HEAP.call_once(|| assert!(allocate(BASE + THUNK_START + THUNKS.bytes) <= TABLES));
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
    host::end(&format!("error: evaluator {what} is full\n"))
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

/// A source that stays for the rest of the process.
pub struct SourceText {
    pub text: &'static [u8],
    /// The file has the time that Nix gives to each file in its store.
    pub is_stored: bool,
    /// `None` if the text is a copy.
    pub map: Option<FileMap>,
}

impl SourceText {
    /// A text that `Texts` keeps, or one of the program.
    pub fn kept(text: &'static [u8]) -> SourceText {
        SourceText { text, is_stored: false, map: None }
    }
}

/// Texts that stay for the rest of the process. Each one has `AFTER` readable bytes after its end.
pub struct Texts {
    start: usize,
    next: usize,
    end: usize,
}

/// As a `Table::shared` of `table.rs`, but at a fixed address, so the run loop needs no load for it. `Region` keeps the memory.
pub struct FixedTable<T, const NUMBER: usize> {
    len: u32,
    room: u32,
    what: &'static str,
    entry: PhantomData<T>,
}

impl<T: Copy, const NUMBER: usize> FixedTable<T, NUMBER> {
    pub fn new(what: &'static str) -> FixedTable<T, NUMBER> {
        let room = room_for(TABLE_BYTES[NUMBER]) / size_of::<T>();
        FixedTable { len: 0, room: room as u32, what, entry: PhantomData }
    }

    pub fn bytes(&self) -> usize {
        self.len as usize * size_of::<T>()
    }

    #[inline(always)]
    pub fn len(&self) -> u32 {
        self.len
    }

    #[inline(always)]
    pub fn start(&self) -> *const T {
        pointer(TABLES + NUMBER * TABLE_STEP) as *const T
    }

    #[inline(always)]
    pub fn get(&self, at: u32) -> T {
        // SAFETY: a number of an entry, which its writer wrote before the number.
        unsafe { *self.place(at) }
    }

    #[inline(always)]
    pub fn place(&self, at: u32) -> *mut T {
        assert!(at < self.room);
        unsafe { self.start().cast_mut().add(at as usize) }
    }

    /// All entries, for a thread that has the lock.
    #[inline(always)]
    pub fn all(&self) -> &[T] {
        // SAFETY: `extend` wrote the first `len` entries.
        unsafe { std::slice::from_raw_parts(self.start(), self.len as usize) }
    }

    /// Returns the index of the entry.
    #[inline]
    pub fn push(&mut self, entry: T) -> u32 {
        self.extend(&[entry])
    }

    /// Returns the index of the first entry.
    pub fn extend(&mut self, entries: &[T]) -> u32 {
        let first = self.len;
        if entries.len() > (self.room - first) as usize {
            exit_full(self.what);
        }
        // SAFETY: there is room, and nobody has a reference to it.
        unsafe {
            std::ptr::copy_nonoverlapping(entries.as_ptr(), self.start().cast_mut().add(first as usize), entries.len())
        };
        self.len += entries.len() as u32;
        first
    }

    /// Drops the entries from `len` on.
    pub fn truncate(&mut self, len: u32) {
        self.len = self.len.min(len);
    }
}

/// A large file whose text is mapped.
#[derive(Clone, Copy)]
pub struct FileMap(&'static [u8]);

impl FileMap {
    /// Gives the memory back. A later read gets the bytes from the file again.
    pub fn let_go(self) {
        // SAFETY: only `Texts::read` makes this, of a map that nobody writes.
        unsafe { memory::discard(self.0.as_ptr().addr(), self.0.len()) }.expect("madvise");
    }
}

/// Files up to this size are read, because a map of a small file costs more than its copy.
const LARGE_FILE: usize = 128 << 10;
/// The places in a source have 32 bits, and Nix cannot read such a source, too.
pub const MAX_SOURCE: usize = 1 << 31;
/// `mtimeStore` in N/../libstore/posix-fs-canonicalise.cc.
const STORE_TIME: i64 = 1;
/// A copy by the kernel to such an address is fast.
const TEXT_ALIGN: usize = 64;

/// The areas of all threads.
static TEXT_AREAS: Mutex<TextAreas> = Mutex::new(TextAreas { used: Vec::new(), free: Vec::new() });

struct TextAreas {
    used: Vec<(usize, usize)>,
    free: Vec<(usize, usize)>,
}

/// Gives the memory of an evaluator back that has ended, for a process that goes on without it. Nobody has a text of a file
/// any more.
pub fn give_all_back() {
    let mut areas = TEXT_AREAS.lock().expect("no panic");
    for (start, bytes) in std::mem::take(&mut areas.used) {
        unsafe { memory::discard(start, bytes) }.expect("madvise");
        areas.free.push((start, bytes));
    }
    for control in CONTROLS.iter().filter_map(OnceLock::get) {
        unsafe { memory::discard(*control, HELPER_STACK_BYTES - STACK_GUARD_BYTES) }.expect("madvise");
    }
}

impl Texts {
    pub fn new() -> Result<Texts> {
        let mut areas = TEXT_AREAS.lock().expect("no panic");
        let (start, bytes) = match areas.free.pop() {
            Some(area) => area,
            None => TEXTS.reserve(0)?,
        };
        areas.used.push((start, bytes));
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

    /// Reads a file, or maps a large one. `in_store` says that the path is in the store folder.
    pub fn read(&mut self, path: &[u8], in_store: bool) -> Result<SourceText> {
        let mut limit = LARGE_FILE;
        loop {
            let room = self.room(limit);
            let own = own_path(path);
            let (size, changed) = match &own {
                Some(path) => native::files::read_with_time(HERE, path, room)?,
                None => (host::read(path, room)?, 0),
            };
            let is_stored = in_store && changed == STORE_TIME;
            if size <= limit {
                self.advance(size);
                return Ok(SourceText { text: &room[..size], is_stored, map: None });
            }
            if size > MAX_SOURCE {
                return Err(ErrorKind::FileTooLarge.into());
            }
            if let Some(path) = own.filter(|_| is_stored) {
                let text = unsafe { native::files::map(HERE, &path) }?;
                return Ok(SourceText { text, is_stored, map: Some(FileMap(text)) });
            }
            limit = size;
        }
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

fn kind_of_host(kind: i32) -> FileKind {
    match kind {
        1 => FileKind::Regular { executable: false },
        2 => FileKind::Regular { executable: true },
        3 => FileKind::Dir,
        4 => FileKind::Link,
        _ => FileKind::Other,
    }
}

pub(crate) fn path_of(path: &[u8]) -> &Path {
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

/// The path that this process can read. `None`: only the host can.
pub(crate) fn own_path(path: &[u8]) -> Option<Cow<'_, [u8]>> {
    if host::is_there() { host::direct(path) } else { Some(path.into()) }
}

/// The kind of a file. It does not follow a link.
pub fn lstat(path: &[u8]) -> Result<FileKind> {
    let Some(path) = own_path(path) else { return host::kind(path).map(kind_of_host) };
    std::fs::symlink_metadata(path_of(&path)).map(|meta| kind_of(&meta))
}

/// The kind of a file, or of what a link leads to.
pub fn stat(path: &[u8]) -> Result<FileKind> {
    // `Vm::access` has followed the links.
    if host::is_there() {
        return lstat(path);
    }
    std::fs::metadata(path_of(path)).map(|meta| kind_of(&meta))
}

/// The kind of a file and the time of its last change, which a host does not tell.
pub fn kind_and_time(path: &[u8]) -> Result<(FileKind, i64)> {
    use std::os::unix::fs::MetadataExt;
    if host::is_there() {
        return Ok((lstat(path)?, 0));
    }
    let meta = std::fs::symlink_metadata(path_of(path))?;
    Ok((kind_of(&meta), meta.mtime()))
}

pub fn read_file(path: &[u8]) -> Result<Vec<u8>> {
    let Some(path) = own_path(path) else { return host::read_all(path) };
    std::fs::read(path_of(&path))
}

const O_NONBLOCK: i32 = 0o4000;
const EISDIR: i32 = 21;

/// A file as Nix reads its sources: the size in its status counts. This is 0 for a file in `/proc`. A file that is not regular
/// gives the error of a folder.
pub fn read_source(path: &[u8]) -> Result<Vec<u8>> {
    let Some(path) = own_path(path) else { return host::read_all(path) };
    // The open of a pipe must not wait for a writer.
    let file = std::fs::File::options().read(true).custom_flags(O_NONBLOCK).open(path_of(&path))?;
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
    let Some(path) = own_path(path) else { return host::read_all(path) };
    std::fs::read_link(path_of(&path)).map(|target| target.into_os_string().into_vec())
}

/// The path without any link in it. It fails if there is no such file.
pub fn real_path(path: &[u8]) -> Result<Vec<u8>> {
    std::fs::canonicalize(path_of(path)).map(|path| path.into_os_string().into_vec())
}

/// The names in a folder with their kinds, in no order.
pub fn read_dir(path: &[u8]) -> Result<Vec<(Vec<u8>, FileKind)>> {
    let Some(path) = own_path(path) else {
        return Ok(host::list(path)?.into_iter().map(|(name, kind)| (name, kind_of_host(kind))).collect());
    };
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path_of(&path))? {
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

/// The folder of `~/`.
pub fn home() -> Vec<u8> {
    if host::is_there() { host::home() } else { env(b"HOME").unwrap_or_default() }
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

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    #[test]
    fn a_large_file_can_give_its_memory_back() {
        let file = std::env::temp_dir().join(format!("large-{}", std::process::id()));
        let expected = b"some text ".repeat(LARGE_FILE / 5);
        std::fs::write(&file, &expected).unwrap();
        let path = file.as_os_str().as_bytes();
        let mut texts = Texts::new().unwrap();
        let read = texts.read(path, true).unwrap();
        assert!(!read.is_stored && read.map.is_none());
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(STORE_TIME as u64);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        assert!(!texts.read(path, false).unwrap().is_stored);
        let read = texts.read(path, true).unwrap();
        assert!(read.is_stored && read.text == expected);
        read.map.expect("a map").let_go();
        assert!(read.text == expected);
        assert!(SourceText::kept(texts.keep(b"small")).map.is_none());
        std::fs::remove_file(&file).unwrap();
    }
}
