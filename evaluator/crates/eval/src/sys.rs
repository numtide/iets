//! A thin layer over the crate `native` and the file system.

use std::cell::Cell;
use std::io::{Error, ErrorKind, Result};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ops::{Index, IndexMut};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use native::files::{AFTER, Facts, FileReader, OnDisk, Opened};
use native::host;
use native::vm::{PAGE, private_bytes};

use crate::ahead::{self, Pace};
use crate::hash::{Algo, Digest, Hasher};
use crate::padded::Padded;
use crate::par::MAX_THREADS;
use crate::sym::MOST;
use crate::word::{BASE, Sym};

/// The tables of `code.rs` that the run loop reads, below all other areas. On Linux, the first one is at `0x1800_0000`, so all of
/// them have addresses of 31 bits. A program with a fixed place lies at `0x40_0000`, so the space below is for its data.
const TABLES: usize = BASE - 0x4400_0000;
/// The other tables of `code.rs`, after the thunks.
const MORE_TABLES: usize = BASE + THUNK_START + THUNKS.bytes;
const TABLE_STEP: usize = 1 << 28;
/// How many tables `code.rs` has.
pub const TABLE_COUNT: usize = 14;
/// The number of the code itself.
pub const WORDS: usize = 5;
/// The number of the constant objects. They lie after the code, so a word can say where they are.
const CONSTANT_OBJECTS: usize = 13;
/// The address and the largest size of each table, by its number. See the constants in `code.rs`.
const TABLE_AREAS: [(usize, usize); TABLE_COUNT] = [
    (TABLES, 1 << 28),
    (TABLES + TABLE_STEP, 1 << 28),
    (TABLES + 2 * TABLE_STEP, 1 << 28),
    (TABLES + 3 * TABLE_STEP, 1 << 28),
    (TABLES + 4 * TABLE_STEP, 1 << 26),
    (CODE_START, CODE_BYTES),
    (MORE_TABLES, 1 << 29),
    (MORE_TABLES + 2 * TABLE_STEP, 1 << 28),
    (MORE_TABLES + 3 * TABLE_STEP, 1 << 28),
    (MORE_TABLES + 4 * TABLE_STEP, 1 << 28),
    (MORE_TABLES + 5 * TABLE_STEP, 1 << 26),
    (MORE_TABLES + 6 * TABLE_STEP, 1 << 26),
    (MORE_TABLES + 7 * TABLE_STEP, 1 << 26),
    (CODE_START + CODE_BYTES, CONSTANT_BYTES),
];
const _: () = assert!(TABLE_AREAS[4].0 + TABLE_AREAS[4].1 <= BASE);
const _: () = assert!(CODE_START % (1 << 32) < 1 << 31);

/// The tables of the run loop start at different places of a page. At the same place, their first entries, which a program uses
/// most, would be in the same few sets of the first cache.
const STAGGER: usize = 512;

const fn table_start(table: usize) -> usize {
    TABLE_AREAS[table].0 + stagger(table)
}

const fn stagger(table: usize) -> usize {
    if table < WORDS { (table + 1) * STAGGER } else { 0 }
}

/// The start of a control stack in its area, for the same reason.
const CONTROL_START: usize = (WORDS + 1) * STAGGER;

/// Whether a table lies between the stacks and the objects. It is as large as it wants then, even in a limited address space.
const fn has_whole_area(table: usize) -> bool {
    matches!(table, WORDS | CONSTANT_OBJECTS)
}

/// The address and the room of each other table.
fn table_areas() -> impl Iterator<Item = (usize, usize)> {
    let own = |&number: &usize| !has_whole_area(number);
    (0..TABLE_COUNT).filter(own).map(|number| (TABLE_AREAS[number].0, room_for(TABLE_AREAS[number].1)))
}

/// The operand stack, the code, the objects, then the thunks. All of the first two parts has addresses of 32 bits.
pub const STACK_BYTES: usize = 64 << 20;
/// The operand stack of each helper thread, after the first one. Its control stack has this size, too.
const HELPER_STACK_BYTES: usize = 8 << 20;
const ALL_STACK_BYTES: usize = STACK_BYTES + (MAX_THREADS - 1) * HELPER_STACK_BYTES;
pub const CODE_START: usize = BASE + ALL_STACK_BYTES;
pub const CODE_BYTES: usize = (1 << 30) - CONSTANT_BYTES;
const CONSTANT_BYTES: usize = 1 << 28;
/// The offset of the first object.
pub const OBJECT_START: usize = ALL_STACK_BYTES + CODE_BYTES + CONSTANT_BYTES;
/// The offset of the first thunk. A word says how far a thunk is from `BASE`, so a small heap has the same offset.
pub const THUNK_START: usize = 16 << 30;
/// An access here ends the process with a text, so the hot paths need no check of their own.
const GUARD_BYTES: usize = 64 << 20;
const STACK_GUARD_BYTES: usize = 2 << 20;
const HUGE_PAGE: usize = 2 << 20;
/// The first bytes of an area are in small pages. A small program with many threads uses only these.
const HUGE_FROM: usize = 4 << 20;

/// If the system has no free area of 2 MiB more, each huge page costs a long search. A program for users must not depend on that, so
/// with a host all pages are small. This costs about 5 % when there are free areas.
fn huge_from() -> usize {
    if native::host::is_there() || cfg!(target_os = "macos") { memory::SMALL_PAGES } else { HUGE_FROM }
}

/// The end of what the main thread can use of its operand stack.
pub const OPERANDS_END: usize = BASE + STACK_BYTES - STACK_GUARD_BYTES;
/// The bytes of the operand stack of a helper.
pub const HELPER_OPERANDS: usize = HELPER_STACK_BYTES - STACK_GUARD_BYTES;
const CONTROL_BYTES: usize = 64 << 20;

/// The text and the exit status of Nix when its own stack is full.
const STACK_TEXT: &str = "error: stack overflow (possible infinite recursion)\n";
const HEAP_TEXT: &str = "error: evaluator heap is full\n";

/// The largest allocation that cannot jump over a guard.
pub const LARGE_WORDS: usize = GUARD_BYTES / 4;

/// A limited address space has this for the areas with a fixed size, for the program and for `malloc`.
const FIXED_BYTES: usize = 3 << 29;
/// With this much more, each table and the native stack get the room that they want.
const ENOUGH_BYTES: usize = 20 << 29;

/// How much room an area wants, and which part of a limited address space it can have. The tables of `code.rs` and the
/// native stack need the rest.
struct Room {
    bytes: usize,
    share: usize,
    /// How many percent of `most_bytes` it can have. Nixpkgs makes 2 bytes of objects for each byte of thunks.
    percent: usize,
    has_huge_pages: bool,
}

const OBJECTS: Room = Room { bytes: THUNK_START - OBJECT_START, share: 5, percent: 80, has_huge_pages: true };
const THUNKS: Room = Room { bytes: 8 << 30, share: 10, percent: 45, has_huge_pages: true };
const TEXTS: Room =
    Room { bytes: if cfg!(miri) { 16 << 20 } else { 8 << 30 }, share: 8, percent: 100, has_huge_pages: false };

/// See `limit_room`.
static MOST_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Objects and thunks get about so many bytes of addresses, if this comes before the first evaluator of the process.
pub fn limit_room(bytes: usize) {
    MOST_BYTES.store(bytes, Ordering::Relaxed);
}

/// What the process has and what the system can still give to it, together, at the last question to the host. `usize::MAX`: nobody
/// knows it, and then the memory is never full.
static ALL_MEMORY: AtomicUsize = AtomicUsize::new(usize::MAX);
/// The part of it that was free.
static FREE_MEMORY: AtomicUsize = AtomicUsize::new(usize::MAX);
/// The next question comes when the process has so much.
static NEXT_QUESTION: AtomicUsize = AtomicUsize::new(usize::MAX);
/// The time of the last question.
static LAST_QUESTION: Mutex<Option<Instant>> = Mutex::new(None);
/// `can_end` and `most` of `ec_memory`.
static CAN_END: AtomicBool = AtomicBool::new(false);
static MOST_MEMORY: AtomicUsize = AtomicUsize::new(usize::MAX);

/// How full the memory is. A part of all, but at least so many bytes, is free.
#[derive(Clone, Copy)]
pub(crate) enum Full {
    /// Work ahead ends. The main thread can still go on alone until a collection is possible.
    ForHelpers,
    /// A collection comes, also if it frees little.
    Yes,
    /// The system ends this process soon.
    Lost,
}

impl Full {
    fn left(self, all: usize) -> usize {
        let (part, least) = match self {
            Full::ForHelpers => (3, 48),
            Full::Yes => (16, 32),
            Full::Lost => (32, 12),
        };
        (all / part).max(least << 20)
    }
}

/// For a new evaluator, and after a collection. The free memory changes all the time, because other processes have some of it, too.
pub(crate) fn ask_memory() -> Option<usize> {
    const LEAST: usize = 16 << 20;
    const MOST: usize = 256 << 20;
    if !host::is_there() {
        return None;
    }
    let own = private_bytes()?;
    let Some(memory) = host::memory() else {
        ALL_MEMORY.store(usize::MAX, Ordering::Relaxed);
        FREE_MEMORY.store(usize::MAX, Ordering::Relaxed);
        return None;
    };
    let free = memory.free as usize;
    FREE_MEMORY.store(free, Ordering::Relaxed);
    ALL_MEMORY.store(own.saturating_add(free), Ordering::Relaxed);
    CAN_END.store(memory.can_end != 0, Ordering::Relaxed);
    MOST_MEMORY.store(memory.most as usize, Ordering::Relaxed);
    NEXT_QUESTION.store(own.saturating_add((free / 16).clamp(LEAST, MOST)), Ordering::Relaxed);
    *LAST_QUESTION.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    Some(own.saturating_add(free))
}

pub(crate) fn has_memory_limit() -> bool {
    ALL_MEMORY.load(Ordering::Relaxed) != usize::MAX
}

/// It reads a file, so ask only after some megabytes.
pub(crate) fn is_memory(full: Full) -> bool {
    is_memory_after(full, 0)
}

/// The same for the time after the process has taken so many bytes more.
#[cold]
fn is_memory_after(full: Full, bytes: usize) -> bool {
    // In a full memory, each of many helpers asks again and again, and the host has to read many files.
    const NEW: Duration = Duration::from_millis(5);
    let is_over = |own: usize, all: usize| own.saturating_add(full.left(all)) > all;
    let is_new =
        || LAST_QUESTION.lock().unwrap_or_else(PoisonError::into_inner).is_some_and(|last| last.elapsed() < NEW);
    let all = ALL_MEMORY.load(Ordering::Relaxed);
    if all == usize::MAX {
        return false;
    }
    // What a collection left empty is in the process, and the helpers fill it again.
    let kept = match full {
        Full::ForHelpers => HEAP_TOUCHED.load(Ordering::Relaxed).saturating_sub(crate::ahead::heap_bytes()),
        Full::Yes | Full::Lost => 0,
    };
    let Some(own) = private_bytes().map(|own| own.saturating_add(bytes).saturating_sub(kept)) else { return false };
    if own < NEXT_QUESTION.load(Ordering::Relaxed) && !is_over(own, all) {
        return false;
    }
    if is_new() {
        // The lock shows the answer to that question.
        return is_over(own, ALL_MEMORY.load(Ordering::Relaxed));
    }
    ask_memory().is_some_and(|all| is_over(own, all))
}

/// What the process may have while helpers work ahead.
pub(crate) fn most_for_helpers() -> Option<usize> {
    let all = ALL_MEMORY.load(Ordering::Relaxed);
    (all != usize::MAX).then(|| all.saturating_sub(Full::ForHelpers.left(all)))
}

/// The evaluation has to end before it takes so many bytes, because the system would end the process. That is only of use if it can
/// begin again with less memory, so not if other processes have nearly all.
#[inline]
pub(crate) fn has_to_end(bytes: usize) -> bool {
    CAN_END.load(Ordering::Relaxed) && has_to_end_soon(bytes)
}

#[cold]
#[inline(never)]
fn has_to_end_soon(bytes: usize) -> bool {
    const LEAST: usize = 256 << 20;
    let least = LEAST.min(MOST_MEMORY.load(Ordering::Relaxed) / 2);
    is_memory_after(Full::Lost, bytes) && private_bytes().is_some_and(|own| own.saturating_add(bytes) >= least)
}

/// Before the process takes so many bytes at once: a table that grows, or a large object. The looks at the heap see such a step too
/// late.
#[inline]
pub(crate) fn need_memory(bytes: usize) {
    if bytes >= LEAST_NEED && has_to_end(bytes) {
        exit_memory();
    }
}

/// For less, nobody has to ask.
pub const LEAST_NEED: usize = 1 << 20;

/// The same for the allocator. A helper cannot leave there, because it can be in the middle of a change. What it takes is small, or
/// it has asked.
#[cold]
pub fn need_memory_for_area(bytes: usize) {
    if !crate::ahead::is_helper() && !ONLY_RESERVES.get() {
        need_memory(bytes);
    }
}

thread_local! {
    static ONLY_RESERVES: Cell<bool> = const { Cell::new(false) };
}

/// For an area that gets most of its pages later, or never.
pub(crate) fn only_reserve<T>(make: impl FnOnce() -> T) -> T {
    ONLY_RESERVES.set(true);
    let made = make();
    ONLY_RESERVES.set(false);
    made
}

/// Another evaluation has to do the work. One thread needs less memory than many, and mostly less than Nix.
#[cold]
pub(crate) fn exit_memory() -> ! {
    const TEXT: &str = "error: evaluator memory is full\n";
    crate::ahead::leave_if_helper();
    if crate::par::is_on() { host::end_to_begin_in_order(TEXT) } else { host::end(TEXT) }
}

/// `bytes`, or a quarter of the free memory, if that is less.
pub(crate) fn step_in_memory(bytes: usize) -> usize {
    bytes.min(FREE_MEMORY.load(Ordering::Relaxed) / 4)
}

/// `bytes`, or so many percent of what objects and thunks can have, if that is less. The host needs the rest.
pub(crate) fn part_of_memory(bytes: usize, percent: usize) -> usize {
    let most = (ALL_MEMORY.load(Ordering::Relaxed) / 4 * 3).min(MOST_BYTES.load(Ordering::Relaxed));
    bytes.min(most / 100 * percent)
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
            match memory::reserve(at, bytes, if self.has_huge_pages { huge_from() } else { memory::SMALL_PAGES }) {
                Ok(start) => return Ok((start.addr(), bytes)),
                Err(error) if bytes <= least => return Err(error),
                Err(_) => bytes /= 2,
            }
        }
    }
}

/// The smaller value of `ulimit -v` and `ulimit -d` in bytes, without the fixed part.
fn free_bytes() -> Option<usize> {
    static LIMIT: OnceLock<Option<usize>> = OnceLock::new();
    LIMIT.get_or_init(address_limit).map(|limit| limit.saturating_sub(FIXED_BYTES))
}

fn address_limit() -> Option<usize> {
    if cfg!(miri) {
        return None;
    }
    native::vm::limit()
}

/// How many of the `bytes` for a table or a stack fit.
pub fn room_for(bytes: usize) -> usize {
    let part = |free: usize| (bytes as u128 * free.min(ENOUGH_BYTES) as u128 / ENOUGH_BYTES as u128) as usize;
    free_bytes().map_or(bytes, part)
}

/// Whether the address space has a limit. Then there is no room for the stacks of helper threads.
pub fn has_address_limit() -> bool {
    free_bytes().is_some()
}

static IN_USE: AtomicBool = AtomicBool::new(false);
/// The offsets of the next parts of the heap, for several threads.
static NEXT_OBJECTS: AtomicUsize = AtomicUsize::new(0);
static NEXT_THUNKS: AtomicUsize = AtomicUsize::new(0);
/// See `Part::note_old`.
static OLD_OBJECTS: AtomicUsize = AtomicUsize::new(0);
static OLD_THUNKS: AtomicUsize = AtomicUsize::new(0);
/// How many bytes the heap can have before the next collection, and how many threads there are.
static HEAP_GOAL: AtomicUsize = AtomicUsize::new(usize::MAX);
/// The next collection is due when the heap has so many bytes. `HEAP_GOAL` is larger if none is possible then.
static DUE: AtomicUsize = AtomicUsize::new(usize::MAX);

pub(crate) fn set_due(bytes: usize) {
    DUE.store(bytes, Ordering::Relaxed);
}

pub(crate) fn is_over_goal(bytes: usize) -> bool {
    bytes > DUE.load(Ordering::Relaxed)
}
static HEAP_THREADS: AtomicUsize = AtomicUsize::new(1);

/// The memory of one heap. The address is fixed, so a process has one at a time.
pub struct Region {
    areas: Areas,
    /// `None` if all new pages are small.
    huge_pages: Option<Growth>,
}

/// The size of the heap and `system_time` at the last look.
#[derive(Default)]
struct Growth {
    bytes: usize,
    time: Duration,
    /// The time above `MOST_TIME`. Fast looks take it away again.
    over: Duration,
}

/// The system needs about 0.2 ms for 1 MiB of huge pages and 0.6 ms for small ones. Without free areas of 2 MiB, it searches for one at
/// each fault, and can need 12 ms.
const MOST_TIME: Duration = Duration::from_micros(1500);
/// The time is for the whole process: several threads that read files at the start, and collections, can be 80 ms over.
const MOST_OVER: Duration = Duration::from_millis(200);

impl Growth {
    fn is_slow(&mut self, bytes: usize, time: Duration) -> bool {
        let expected = MOST_TIME * (bytes.saturating_sub(self.bytes) >> 10) as u32 / 1024;
        let over = (self.over + time.saturating_sub(self.time)).saturating_sub(expected);
        *self = Growth { bytes, time, over };
        over > MOST_OVER
    }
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
        OLD_OBJECTS.store(0, Ordering::Relaxed);
        OLD_THUNKS.store(0, Ordering::Relaxed);
        set_heap_goal(usize::MAX, 1);
        let huge_pages =
            (huge_from() != memory::SMALL_PAGES).then(|| Growth { time: system_time(), ..Growth::default() });
        areas.map(|areas| Region { areas, huge_pages }).map_err(Error::from_raw_os_error)
    }

    /// The stacks of the main thread.
    pub fn stacks(&self) -> Stacks {
        Stacks::new(BASE, STACK_BYTES, self.areas.control, CONTROL_BYTES)
    }

    /// The bytes for objects and for thunks.
    pub fn rooms(&self) -> (usize, usize) {
        (self.areas.objects, self.areas.thunks)
    }

    /// The heap has so many bytes now. If the last ones took the system too long, all new pages are small from now on.
    pub fn look_at_huge_pages(&mut self, bytes: usize) {
        if !self.huge_pages.as_mut().is_some_and(|last| last.is_slow(bytes, system_time())) {
            return;
        }
        self.huge_pages = None;
        let areas = [
            (CODE_START, CODE_BYTES + CONSTANT_BYTES),
            (BASE + OBJECT_START, self.areas.objects),
            (BASE + THUNK_START, self.areas.thunks),
        ];
        for (start, bytes) in areas {
            native::vm::use_small_pages(pointer(start), bytes);
        }
    }
}

fn system_time() -> Duration {
    if cfg!(miri) { Duration::ZERO } else { native::program::system_time() }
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
    fn new(operands: usize, operand_bytes: usize, control: usize, bytes: usize) -> Stacks {
        Stacks { operands, operand_bytes, control: control + CONTROL_START, control_bytes: bytes - CONTROL_START }
    }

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
        Ok(Stacks::new(operands, HELPER_STACK_BYTES, control, HELPER_STACK_BYTES))
    }
}

/// A number for each symbol, for one thread. It is 0 until the thread writes it, and only what is written takes memory.
pub struct NameTable {
    start: *mut u64,
    room: usize,
}

impl NameTable {
    /// That of helper `number`, or of the main thread for 0. The memory stays for the next one with this number.
    pub fn of_thread(number: u32) -> Result<NameTable> {
        static AREAS: [OnceLock<usize>; MAX_THREADS] = [const { OnceLock::new() }; MAX_THREADS];
        let room = room_for(if cfg!(miri) { 1 << 23 } else { MOST * size_of::<u64>() });
        let known = &AREAS[number as usize];
        if known.get().is_none() {
            let _ = known.set(memory::reserve(0, room, memory::SMALL_PAGES)?.addr());
        }
        let start = pointer(*known.get().expect("a table")) as *mut u64;
        if cfg!(miri) {
            unsafe { start.write_bytes(0, room / size_of::<u64>()) };
        }
        Ok(NameTable { start, room: room / size_of::<u64>() })
    }

    /// Ends the process if there is no place for so many symbols.
    pub fn check_room(&self, symbols: usize) {
        if symbols > self.room {
            exit_full("symbol table");
        }
    }
}

impl Index<Sym> for NameTable {
    type Output = u64;

    #[inline(always)]
    fn index(&self, name: Sym) -> &u64 {
        assert!((name as usize) < self.room);
        // SAFETY: a place of the area, which only this thread uses.
        unsafe { &*self.start.add(name as usize) }
    }
}

impl IndexMut<Sym> for NameTable {
    #[inline(always)]
    fn index_mut(&mut self, name: Sym) -> &mut u64 {
        assert!((name as usize) < self.room);
        // SAFETY: as in `index`.
        unsafe { &mut *self.start.add(name as usize) }
    }
}

impl Drop for NameTable {
    fn drop(&mut self) {
        // SAFETY: the area of this thread.
        unsafe { memory::discard(self.start.addr(), self.room * size_of::<u64>()) }.expect("madvise");
    }
}

/// Entries of the collector at addresses that never change, so several threads can add to them. What nobody wrote is 0.
pub(crate) struct Lasting<T> {
    start: *mut T,
    room: usize,
    next: AtomicU32,
    what: &'static str,
}

/// How many of them there are.
const LASTING: usize = 3;

impl<T: Copy> Lasting<T> {
    /// Number `number`. The memory stays for the next evaluator, which wants the same room.
    pub fn new(number: usize, room: usize, what: &'static str) -> Lasting<T> {
        static AREAS: [OnceLock<(usize, usize)>; LASTING] = [const { OnceLock::new() }; LASTING];
        const LEAST: usize = 1 << 20;
        let (start, room) = *AREAS[number].get_or_init(|| {
            let room = if cfg!(miri) { 1 << 23 } else { room * size_of::<T>() };
            // The heap has most of a small address space already, and other tables need the rest.
            let mut room = if has_address_limit() { (room_for(room) / 16).next_multiple_of(LEAST) } else { room };
            loop {
                match memory::reserve(0, room, memory::SMALL_PAGES) {
                    Ok(start) => return (start.addr(), room),
                    Err(_) if room <= LEAST => exit_full(what),
                    Err(_) => room = (room / 2).next_multiple_of(LEAST),
                }
            }
        });
        let start = pointer(start) as *mut T;
        if cfg!(miri) {
            unsafe { start.write_bytes(0, room / size_of::<T>()) };
        }
        // Entry 0 stays free.
        Lasting { start, room: room / size_of::<T>(), next: AtomicU32::new(1), what }
    }

    /// Ends the process if there is no such entry.
    #[inline(always)]
    pub fn place(&self, at: u32) -> *mut T {
        if at as usize >= self.room {
            exit_full(self.what);
        }
        unsafe { self.start.add(at as usize) }
    }

    /// Entries that `add` has made.
    #[inline(always)]
    pub fn part(&self, first: u32, count: u32) -> &[T] {
        debug_assert!((first + count) as usize <= self.room);
        // SAFETY: nobody changes them again.
        unsafe { std::slice::from_raw_parts(self.start.add(first as usize), count as usize) }
    }

    /// Returns the number of the first one.
    pub fn add(&self, entries: &[T]) -> u32 {
        let first = self.next.fetch_add(entries.len() as u32, Ordering::Relaxed);
        if first as usize + entries.len() > self.room {
            exit_full(self.what);
        }
        // SAFETY: only this thread has these places.
        unsafe { std::ptr::copy_nonoverlapping(entries.as_ptr(), self.start.add(first as usize), entries.len()) };
        first
    }
}

impl<T> Drop for Lasting<T> {
    fn drop(&mut self) {
        // SAFETY: nobody has a reference to an entry.
        unsafe { memory::discard(self.start.addr(), self.room * size_of::<T>()) }.expect("madvise");
    }
}

/// One of the two areas of the heap. With several threads, each one takes parts of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Objects,
    Thunks,
}

impl Part {
    /// What a thread takes at most at once, if it does not need more.
    #[inline(always)]
    pub const fn step(self) -> usize {
        match self {
            Part::Objects => 16 << 20,
            Part::Thunks => 8 << 20,
        }
    }

    /// Each part has a multiple of this. It is a huge page.
    const LEAST_STEP: usize = 2 << 20;

    pub const BOTH_STEPS: usize = Part::Objects.step() + Part::Thunks.step();

    /// What a thread takes. The first part of a helper is small, because many helpers make only little.
    ///
    /// All threads fill their parts at the same time. So parts get smaller shortly before a collection. If not, the heap would
    /// become larger than its goal by one part for each thread.
    pub fn usual_step(self, is_first: bool) -> usize {
        if is_first {
            return Part::LEAST_STEP;
        }
        let left = HEAP_GOAL.load(Ordering::Relaxed).saturating_sub(Part::Objects.taken() + Part::Thunks.taken());
        let share = left / HEAP_THREADS.load(Ordering::Relaxed) / 2;
        if share >= Part::BOTH_STEPS {
            self.step()
        } else {
            (share * self.step() / Part::BOTH_STEPS).max(Part::LEAST_STEP)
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
        let mut start = self.taken();
        loop {
            match self.take_at(start, least, room)? {
                Ok(part) => return Some(part),
                Err(now) => start = now,
            }
        }
    }

    /// As `take`, but only the part that starts at this address, if no other thread has it.
    pub fn take_next(self, start: usize, least: usize, room: usize) -> Option<(usize, usize)> {
        self.take_at(start.checked_sub(self.first())?, least, room)?.ok()
    }

    /// `None` if there is no room, and an error with the start of the next free part if it is another one.
    fn take_at(self, start: usize, least: usize, room: usize) -> Option<std::result::Result<(usize, usize), usize>> {
        let bytes = least.max(1).next_multiple_of(Part::LEAST_STEP);
        let end = start.checked_add(bytes).filter(|&end| end <= room)?;
        let part = (self.first() + start, self.first() + end);
        let result = self.next().compare_exchange(start, end, Ordering::Relaxed, Ordering::Relaxed);
        if result.is_ok() {
            // SAFETY: no other thread has this part, and it has no object yet.
            unsafe { self.clean(part) };
        }
        Some(result.map(|_| part))
    }

    fn old(self) -> &'static AtomicUsize {
        match self {
            Part::Objects => &OLD_OBJECTS,
            Part::Thunks => &OLD_THUNKS,
        }
    }

    /// The free memory before this address is not clean. Each thread cleans the parts that it takes, so nobody has to wait for it.
    pub fn note_old(self, end: usize) {
        self.old().fetch_max(end - self.first(), Ordering::Relaxed);
    }

    /// Makes free memory clean before somebody uses it.
    ///
    /// # Safety
    /// Nobody needs what is there.
    pub unsafe fn clean(self, (start, end): (usize, usize)) {
        let end = end.min(self.first() + self.old().load(Ordering::Relaxed));
        if start < end {
            unsafe { zero(start, end) };
        }
    }

    /// Everything after so many bytes is free again. With one thread only.
    pub fn free_after(self, bytes: usize) -> usize {
        let taken = bytes.next_multiple_of(Part::LEAST_STEP);
        self.next().store(taken, Ordering::Relaxed);
        self.first() + taken
    }

    /// All that is left, for one thread that goes on alone.
    pub fn take_rest(self, room: usize) -> Option<(usize, usize)> {
        let start = self.next().swap(room, Ordering::Relaxed);
        (start < room).then_some((self.first() + start, self.first() + room))
    }

    pub fn first(self) -> usize {
        BASE + if self == Part::Objects { OBJECT_START } else { THUNK_START }
    }
}

impl Region {
    /// Gives the pages of all values back. Nobody may use one after this, but the constants of the code stay.
    pub fn forget_values(&self) {
        let parts = [(BASE + OBJECT_START, self.areas.objects), (BASE + THUNK_START, self.areas.thunks)];
        for (at, bytes) in parts {
            // SAFETY: they are areas of the region, and the caller has no use for them.
            let _ = unsafe { memory::discard(at, bytes) };
        }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // Guards stay as they are: only the pages between them are given back.
        let parts = [
            (self.areas.control, CONTROL_BYTES - STACK_GUARD_BYTES),
            (BASE, STACK_BYTES - STACK_GUARD_BYTES),
            (BASE + STACK_BYTES, if has_address_limit() { 0 } else { ALL_STACK_BYTES - STACK_BYTES }),
            (CODE_START, CODE_BYTES + CONSTANT_BYTES + self.areas.objects),
            (BASE + THUNK_START, self.areas.thunks),
        ];
        for (at, bytes) in parts.into_iter().chain(table_areas()) {
            unsafe { memory::discard(at, bytes) }.expect("madvise");
        }
        IN_USE.store(false, Ordering::Release);
    }
}

fn reserve_areas() -> Result<Areas> {
    let mut reserved = Vec::new();
    let areas = reserve_each(&mut reserved);
    if areas.is_err() {
        // A host goes on, and needs the room.
        reserved.into_iter().for_each(|(at, bytes)| unsafe { memory::release(at, bytes) });
    }
    areas
}

fn reserve_each(reserved: &mut Vec<(usize, usize)>) -> Result<Areas> {
    let mut reserve = |at, bytes, huge_from| -> Result<usize> {
        let start = memory::reserve(at, bytes, huge_from)?.addr();
        reserved.push((start, bytes));
        Ok(start)
    };
    let control = reserve(0, CONTROL_BYTES, memory::SMALL_PAGES)?;
    for (at, bytes) in table_areas() {
        reserve(at, bytes, memory::SMALL_PAGES)?;
    }
    reserve(BASE, if has_address_limit() { STACK_BYTES } else { ALL_STACK_BYTES }, memory::SMALL_PAGES)?;
    reserve(CODE_START, CODE_BYTES + CONSTANT_BYTES, huge_from())?;
    let (at, objects) = OBJECTS.reserve(BASE + OBJECT_START)?;
    reserved.push((at, objects));
    let (at, thunks) = THUNKS.reserve(BASE + THUNK_START)?;
    reserved.push((at, thunks));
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

    pub unsafe fn release(at: usize, bytes: usize) {
        unsafe { vm::release(without_provenance(at), bytes) }
    }
}

/// Miri has no `mmap`. Its first addresses are low, so one large allocation has the fixed address of the heap inside.
#[cfg(miri)]
mod memory {
    use super::{CONSTANT_OBJECTS, PAGE, TABLE_AREAS, TABLES};
    use std::alloc::{Layout, alloc};
    use std::io::Result;
    use std::sync::Once;

    pub const SMALL_PAGES: usize = usize::MAX;

    pub fn reserve(at: usize, bytes: usize, _huge_from: usize) -> Result<*mut u8> {
        static HEAP: Once = Once::new();
        let (last, last_bytes) = TABLE_AREAS[CONSTANT_OBJECTS - 1];
        HEAP.call_once(|| assert!(allocate(last + last_bytes) <= TABLES));
        let at = if at == 0 { allocate(bytes + PAGE).next_multiple_of(PAGE) } else { at };
        Ok(std::ptr::with_exposed_provenance_mut(at))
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

    pub unsafe fn release(_at: usize, _bytes: usize) {}
}

/// A pointer to an address of a region. All numbers become pointers here, and in `code::at`. It is a cast, because the
/// compiler knows nothing of the region.
#[inline(always)]
pub(crate) fn pointer(address: usize) -> *mut u8 {
    address as *mut u8
}

/// The same number, but the optimizer does not know that. It costs no instruction.
#[inline(always)]
pub(crate) fn opaque(number: u32) -> u32 {
    #[cfg(not(miri))]
    // SAFETY: it does nothing.
    unsafe {
        let same;
        #[cfg(target_arch = "x86_64")]
        std::arch::asm!("/* {0:e} */", inlateout(reg) number => same, options(pure, nomem, nostack, preserves_flags));
        #[cfg(target_arch = "aarch64")]
        std::arch::asm!("/* {0:w} */", inlateout(reg) number => same, options(pure, nomem, nostack, preserves_flags));
        same
    }
    #[cfg(miri)]
    number
}

/// Ends the evaluator, because the memory or a table is full. No `tryEval` can catch this. A helper only ends itself. One thread alone
/// needs less, so a host tries that before it goes on without this evaluator.
#[cold]
pub fn exit_full(what: &str) -> ! {
    crate::ahead::leave_if_helper();
    let text = format!("error: evaluator {what} is full\n");
    if crate::par::had_helpers() { host::end_to_begin_in_order(&text) } else { host::end(&text) }
}

/// Takes the memory for all pages of this part at once.
pub fn populate(at: *const u8, bytes: usize) {
    if cfg!(not(miri)) && bytes >= 8 << 10 {
        native::vm::populate(at, bytes);
    }
}

/// For the first part of a helper thread: many helpers make only little, and a huge page would have 2 MiB for that.
pub fn start_small(part: usize) {
    if cfg!(not(miri)) {
        native::vm::use_small_pages(pointer(part), 2 << 20);
    }
}

/// Gives the whole pages of this part back to the system. They stay usable.
pub fn give_back<T>(unused: &mut [MaybeUninit<T>]) {
    let (start, bytes) = (unused.as_ptr().addr(), unused.len() * size_of::<T>());
    let first = start.next_multiple_of(PAGE);
    let end = (start + bytes) / PAGE * PAGE;
    if first < end && bytes >= 64 << 10 {
        // Nothing reads what was there. If the system refuses, the pages stay.
        let _ = unsafe { memory::discard(first, end - first) };
    }
}

/// Makes this part zero. A large part goes back to the system, which gives clean pages for it later.
///
/// # Safety
/// It lies in the region, and nobody needs what is there.
pub unsafe fn clean(from: usize, to: usize) {
    let (first, last) = (from.next_multiple_of(PAGE), to / PAGE * PAGE);
    let zero = |from: usize, to: usize| unsafe { std::ptr::write_bytes(pointer(from), 0, to - from) };
    if last < first + 64 * PAGE || cfg!(miri) || unsafe { memory::discard(first, last - first) }.is_err() {
        return zero(from, to);
    }
    zero(from, first);
    zero(last, to);
}

/// As `clean`, but the memory stays in the process.
///
/// # Safety
/// As for `clean`.
pub unsafe fn zero(from: usize, to: usize) {
    unsafe { std::ptr::write_bytes(pointer(from), 0, to - from) };
}

/// `Heap::resident` at the last look of the main thread.
static HEAP_TOUCHED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn note_touched(bytes: usize) {
    HEAP_TOUCHED.store(bytes, Ordering::Relaxed);
}

pub(crate) fn set_heap_goal(bytes: usize, threads: usize) {
    HEAP_GOAL.store(bytes, Ordering::Relaxed);
    HEAP_THREADS.store(threads, Ordering::Relaxed);
}

/// The parts that all threads together can have taken before they fill them.
pub(crate) fn unfilled() -> usize {
    HEAP_THREADS.load(Ordering::Relaxed) * Part::BOTH_STEPS
}

/// The memory of the process in bytes, if the system tells it.
pub(crate) fn resident() -> Option<usize> {
    native::vm::resident()
}

/// A file with this bit in its mode is executable for Nix.
pub(crate) const OWNER_RUNS: u32 = 0o100;

/// A source that stays for the rest of the process.
pub struct SourceText {
    pub text: Padded<'static>,
    /// The file has the time that Nix gives to each file in its store.
    pub is_stored: bool,
    pub executable: bool,
    /// `None` if the text is a copy.
    pub map: Option<FileMap>,
    /// `Texts` has made the copy.
    is_copy: bool,
}

impl SourceText {
    /// A text that `Texts` keeps.
    pub fn kept(text: Padded<'static>) -> SourceText {
        SourceText { text, is_stored: false, executable: false, map: None, is_copy: true }
    }
}

/// Texts that stay for the rest of the process.
pub struct Texts {
    start: usize,
    next: usize,
    /// The pages before this address have their memory.
    ready: usize,
    end: usize,
}

/// Where a thread writes in a table. See `room.rs`.
#[derive(Clone, Copy)]
pub struct Cursor {
    /// The number of the next entry.
    pub next: u32,
    /// The end of the part that this thread can fill.
    pub end: u32,
    /// The end of the table.
    pub room: u32,
    /// Something did not fit into the part.
    pub is_over: bool,
    what: &'static str,
}

impl Cursor {
    /// The number of the first of `count` new entries. `None` if they do not fit into the part of this thread.
    #[inline(always)]
    fn take(&mut self, count: usize) -> Option<u32> {
        let first = self.next;
        if count > (self.end - first) as usize {
            self.overflow();
            return None;
        }
        self.next += count as u32;
        Some(first)
    }

    #[cold]
    #[inline(never)]
    fn overflow(&mut self) {
        if self.end == self.room {
            exit_full(self.what);
        }
        self.is_over = true;
    }
}

/// As a `Table::shared` of `table.rs`, but at a fixed address, so the run loop needs no load for it. `Region` keeps the memory.
/// This is the handle of one thread.
pub struct FixedTable<T, const NUMBER: usize> {
    pub cursor: Cursor,
    entry: PhantomData<T>,
}

impl<T: Copy, const NUMBER: usize> FixedTable<T, NUMBER> {
    pub fn new(what: &'static str) -> FixedTable<T, NUMBER> {
        let bytes = TABLE_AREAS[NUMBER].1;
        let bytes = if has_whole_area(NUMBER) { bytes } else { room_for(bytes) };
        let room = ((bytes - stagger(NUMBER)) / size_of::<T>()) as u32;
        FixedTable { cursor: Cursor { next: 0, end: room, room, is_over: false, what }, entry: PhantomData }
    }

    /// The bytes of `count` entries.
    pub fn bytes(&self, count: u32) -> usize {
        count as usize * size_of::<T>()
    }

    /// The number of the next entry.
    #[inline(always)]
    pub fn len(&self) -> u32 {
        self.cursor.next
    }

    #[inline(always)]
    pub fn start(&self) -> *const T {
        pointer(table_start(NUMBER)) as *const T
    }

    /// The address of an entry. It is a sum of numbers: from a pointer with a fixed address, LLVM makes one more constant.
    #[inline(always)]
    pub fn entry_at(&self, at: usize) -> *mut T {
        pointer(table_start(NUMBER).wrapping_add(at.wrapping_mul(size_of::<T>()))) as *mut T
    }

    #[inline(always)]
    pub fn get(&self, at: u32) -> T {
        // SAFETY: a number of an entry, which its writer wrote before the number.
        unsafe { *self.place(at) }
    }

    #[inline(always)]
    pub fn place(&self, at: u32) -> *mut T {
        assert!(at < self.cursor.room);
        self.entry_at(at as usize)
    }

    /// Entries that belong together.
    #[inline(always)]
    pub fn part(&self, first: u32, count: u32) -> &'static [T] {
        assert!(first as u64 + count as u64 <= self.cursor.room as u64);
        // SAFETY: as in `get`. The memory stays until the end of the evaluator, and nobody writes an entry again.
        unsafe { std::slice::from_raw_parts(self.start().add(first as usize), count as usize) }
    }

    /// Returns the number of the entry. It is 0 if it does not fit, and `Cursor::is_over` tells it.
    #[inline]
    pub fn push(&mut self, entry: T) -> u32 {
        let Some(number) = self.cursor.take(1) else { return 0 };
        // SAFETY: there is room, and nobody has a reference to it.
        unsafe { self.start().cast_mut().add(number as usize).write(entry) };
        number
    }

    /// Room for some entries, which the caller writes.
    pub fn room(&mut self, count: usize) -> Option<*mut T> {
        self.cursor.take(count).map(|first| self.place(first))
    }

    /// As `push`, for some entries. Returns the number of the first one.
    pub fn extend(&mut self, entries: &[T]) -> u32 {
        let Some(first) = self.cursor.take(entries.len()) else { return 0 };
        // SAFETY: there is room, and nobody has a reference to it.
        unsafe {
            std::ptr::copy_nonoverlapping(entries.as_ptr(), self.start().cast_mut().add(first as usize), entries.len())
        };
        first
    }
}

/// The part of a large file that is mapped.
#[derive(Clone, Copy)]
pub struct FileMap(&'static [u8]);

impl FileMap {
    /// Gives the memory back. A later read gets the bytes from the file again.
    pub fn let_go(self) {
        // SAFETY: only `Texts::read` makes this, of a map that nobody writes.
        unsafe { native::vm::let_go(self.0.as_ptr(), self.0.len()) }.expect("madvise");
    }
}

/// Files up to this size are read, because a map of a small file costs more than its copy.
const LARGE_FILE: usize = 128 << 10;
/// The places in a source have 32 bits, and Nix cannot read such a source, too.
pub const MAX_SOURCE: usize = 1 << 31;
/// `mtimeStore` in N/../libstore/posix-fs-canonicalise.cc.
pub const STORE_TIME: i64 = 1;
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

/// The memory for so many bytes comes at once. Huge pages would cost more, because each thread has an area for texts.
const TEXT_STEP: usize = 64 << 10;

impl Texts {
    pub fn new() -> Result<Texts> {
        let mut areas = TEXT_AREAS.lock().expect("no panic");
        let (start, bytes) = match areas.free.pop() {
            Some(area) => area,
            None => TEXTS.reserve(0)?,
        };
        areas.used.push((start, bytes));
        Ok(Texts { start, next: start, ready: start, end: start + bytes })
    }

    /// Up to the place of the next text.
    pub fn bytes(&self) -> usize {
        self.next.next_multiple_of(TEXT_ALIGN) - self.start
    }

    /// Room for a text and the zeros after it.
    fn room(&mut self, bytes: usize) -> &'static mut [u8] {
        self.next = self.next.next_multiple_of(TEXT_ALIGN);
        self.more(bytes)
    }

    /// Room for so many bytes and `AFTER` more.
    fn more(&mut self, bytes: usize) -> &'static mut [u8] {
        if self.end - self.next < bytes + AFTER {
            exit_full("text area");
        }
        if self.ready - self.next < TEXT_STEP / 4 {
            let step = TEXT_STEP.min(self.end - self.ready);
            populate(pointer(self.ready), step);
            self.ready += step;
        }
        // The region is never given back, and `advance` keeps the next caller away from these bytes.
        unsafe { std::slice::from_raw_parts_mut(pointer(self.next), bytes + AFTER) }
    }

    /// The text of `bytes` bytes that lies in `room`. `take_back` or a read that failed can leave other bytes there.
    fn text(&mut self, room: &'static mut [u8], bytes: usize) -> Padded<'static> {
        let room = &mut room[..bytes + AFTER];
        room[bytes..].fill(0);
        self.advance(bytes + AFTER);
        Padded::new(room)
    }

    fn advance(&mut self, bytes: usize) {
        self.next += bytes;
        self.ready = self.ready.max(self.next.next_multiple_of(PAGE));
    }

    /// Reads a file, or maps a large one. `in_store` says that the path is in the store folder.
    /// Without `follow`, a link is an error.
    pub fn read(&mut self, path: &[u8], in_store: bool, follow: bool) -> Result<SourceText> {
        let mut limit = LARGE_FILE;
        loop {
            let room = self.room(limit);
            let mut file = own(path, |file| Ok((file.open(follow)?, matches!(file, OnDisk::Free(_)))))?;
            let (size, facts) = match &mut file {
                Some((file, _)) => (file.read_into(&mut room[..limit])?, file.facts),
                None => (host::read(path, &mut room[..limit])?, Facts::default()),
            };
            let (is_stored, executable) = (in_store && facts.changed == STORE_TIME, facts.mode & OWNER_RUNS != 0);
            if size <= limit {
                let text = self.text(room, size);
                return Ok(SourceText { text, is_stored, executable, map: None, is_copy: true });
            }
            if size > MAX_SOURCE {
                return Err(ErrorKind::FileTooLarge.into());
            }
            // Another process can change the bytes of a map after the hash of the text. Restricted mode does not trust the store so far.
            if is_stored && let Some((file, true)) = file {
                let (all, mapped) = unsafe { native::files::map(&file) }?;
                let (text, map) = (Padded::new(all), Some(FileMap(mapped)));
                return Ok(SourceText { text, is_stored, executable, map, is_copy: false });
            }
            limit = size;
        }
    }

    /// Nobody has this text, so the next one takes its place if it was the last one.
    pub fn take_back(&mut self, SourceText { text, map, is_copy, .. }: &SourceText) {
        let start = text.as_ptr().addr();
        if *is_copy && self.next == start + text.len() + AFTER {
            self.next = start;
        }
        if let Some(map) = map {
            map.let_go();
        }
    }

    /// For the path of a file. Other bytes can follow it.
    pub fn keep_path(&mut self, path: &[u8]) -> &'static [u8] {
        let room = &mut self.more(path.len())[..path.len()];
        room.copy_from_slice(path);
        self.advance(path.len());
        room
    }

    pub fn keep(&mut self, text: &[u8]) -> Padded<'static> {
        let room = self.room(text.len());
        room[..text.len()].copy_from_slice(text);
        self.text(room, text.len())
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

/// `st_mode`
fn kind_of(mode: u32) -> FileKind {
    match mode & 0o170000 {
        0o100000 => FileKind::Regular { executable: mode & OWNER_RUNS != 0 },
        0o040000 => FileKind::Dir,
        0o120000 => FileKind::Link,
        _ => FileKind::Other,
    }
}

/// The file that this process can read. `None`: only the host can.
pub(crate) fn own_path(path: &[u8]) -> Option<OnDisk<'_>> {
    if host::is_there() { host::direct(path) } else { Some(OnDisk::Free(path.into())) }
}

/// `None`: ask the host. If files are forbidden, a failed `look` can come from a link that is new. Only the host knows who may follow it.
fn own<T>(path: &[u8], look: impl FnOnce(&OnDisk) -> Result<T>) -> Result<Option<T>> {
    let Some(file) = own_path(path) else { return Ok(None) };
    match look(&file) {
        Err(error) if matches!(file, OnDisk::Below(_)) && !is_sure(&error) => Ok(None),
        found => found.map(Some),
    }
}

/// `InvalidInput` is a `readlink` of what is no link. This is frequent.
fn is_sure(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput)
}

/// The kind of a file. It does not follow a link.
pub fn lstat(path: &[u8]) -> Result<FileKind> {
    let mode = own(path, |file| match file {
        OnDisk::Free(path) => std::fs::symlink_metadata(path_of(path)).map(|meta| meta.mode()),
        OnDisk::Below(file) => file.status().map(|facts| facts.mode),
    })?;
    mode.map_or_else(|| host::kind(path).map(kind_of_host), |mode| Ok(kind_of(mode)))
}

/// The kind of a file, or of what a link leads to.
pub fn stat(path: &[u8]) -> Result<FileKind> {
    // `Vm::access` has followed the links.
    if host::is_there() {
        return lstat(path);
    }
    std::fs::metadata(path_of(path)).map(|meta| kind_of(meta.mode()))
}

/// The time of the last change of a file, in seconds since 1970. A host does not tell it, and has no use for it.
pub fn change_time(path: &[u8]) -> Result<i64> {
    if host::is_there() { Ok(0) } else { std::fs::symlink_metadata(path_of(path)).map(|meta| meta.mtime()) }
}

/// Reads a small file as `Opened::read_into` does. A link is an error.
pub(crate) fn read_with_facts(path: &[u8], to: &mut [u8]) -> Result<(usize, Facts)> {
    if let Some(mut file) = own(path, |file| file.open(false))? {
        return Ok((file.read_into(to)?, file.facts));
    }
    let runs = lstat(path)? == FileKind::Regular { executable: true };
    check_size_for_host(path)?;
    let size = host::read(path, to)?;
    Ok((size, Facts { size, changed: 0, mode: if runs { OWNER_RUNS } else { 0 } }))
}

pub fn read_file(path: &[u8]) -> Result<Vec<u8>> {
    if !host::is_there() {
        return std::fs::read(path_of(path));
    }
    // This is a derivation, which is no link.
    let file = own(path, |file| file.open(false))?;
    file.map_or_else(|| read_all_by_host(path), Opened::read_all)
}

/// The size of a regular file, or 0 if only the host knows it. `None` if it is no file and no folder, or a link that is new.
pub fn size_to_read(path: &[u8]) -> Result<Option<usize>> {
    let Some(own) = own_path(path) else { return size_by_host(path) };
    let (mode, size) = match &own {
        OnDisk::Free(path) => std::fs::metadata(path_of(path)).map(|about| (about.mode(), about.len() as usize))?,
        OnDisk::Below(file) => match file.status() {
            Ok(facts) => (facts.mode, facts.size),
            Err(error) if is_sure(&error) => return Err(error),
            Err(_) => return Ok(None),
        },
    };
    Ok(match kind_of(mode) {
        FileKind::Regular { .. } => Some(size),
        FileKind::Dir => Some(0),
        FileKind::Link | FileKind::Other => None,
    })
}

/// The host comes first: only it knows who may look at the path, and the main thread does not wait for a helper that is in the host.
/// The path has no links.
fn size_by_host(path: &[u8]) -> Result<Option<usize>> {
    Ok(match kind_of_host(host::kind(path)?) {
        FileKind::Regular { .. } => {
            // The host can have files that are not on the disk. All of them have a small size, or the host has them in the memory.
            let about = std::fs::symlink_metadata(path_of(path)).ok().filter(|about| about.is_file());
            Some(about.map_or(0, |about| about.len() as usize))
        }
        FileKind::Other => None,
        FileKind::Dir | FileKind::Link => Some(0),
    })
}

/// The host reads a whole file at once, and it does not tell the size before.
fn check_size_for_host(path: &[u8]) -> Result<()> {
    let is_fine = !ahead::is_helper() || size_to_read(path)?.is_some_and(ahead::may_make);
    if is_fine { Ok(()) } else { Err(ErrorKind::Interrupted.into()) }
}

fn read_all_by_host(path: &[u8]) -> Result<Vec<u8>> {
    check_size_for_host(path)?;
    host::read_all(path)
}

/// Gives the size of a file and a part of it, again and again. A file without bytes has one part. It has the rules of
/// `read_source`.
pub(crate) fn read_parts(path: &[u8], reader: &mut Option<FileReader>, to: &mut dyn FnMut(usize, &[u8])) -> Result<()> {
    let Some(mut file) = own(path, |file| file.open(true))? else {
        check_size_for_host(path)?;
        return host::read_parts(path, u64::MAX, to).map(drop);
    };
    reader.get_or_insert_with(FileReader::new).read(&mut file, to)
}

/// The digest of the bytes of a file, and their number. If a helper has to end, the digest is wrong: see `ahead.rs`.
pub(crate) fn hash_file(path: &[u8], algo: Algo) -> Result<(Digest, u64)> {
    let (mut hasher, mut bytes) = (Hasher::new(algo), 0);
    read_parts(path, &mut None, &mut |size, part| {
        bytes = size as u64;
        if !ahead::must_end() {
            hasher.update(part);
        }
    })?;
    Ok((hasher.finish(), bytes))
}

/// A file as Nix reads its sources: the size in its status counts. This is 0 for a file in `/proc`. A file that is not regular
/// gives the error of a folder.
pub fn read_source(path: &[u8]) -> Result<Vec<u8>> {
    let file = own(path, |file| file.open(true))?;
    file.map_or_else(|| read_all_by_host(path), Opened::read_all)
}

/// The text of an error without the number that Rust adds.
pub fn reason(error: &Error) -> String {
    let text = error.to_string();
    text.split(" (os error").next().unwrap_or_default().to_string()
}

pub fn read_link(path: &[u8]) -> Result<Vec<u8>> {
    let text = own(path, |file| match file {
        OnDisk::Free(path) => std::fs::read_link(path_of(path)).map(|target| target.into_os_string().into_vec()),
        OnDisk::Below(file) => file.read_link(),
    })?;
    text.map_or_else(|| host::read_link(path), Ok)
}

/// The path without any link in it. It fails if there is no such file.
pub fn real_path(path: &[u8]) -> Result<Vec<u8>> {
    std::fs::canonicalize(path_of(path)).map(|path| path.into_os_string().into_vec())
}

/// Whether a read of a file will work, as far as its rights say.
pub fn is_readable(path: &[u8], kind: FileKind) -> bool {
    !matches!(kind, FileKind::Regular { .. })
        || match own_path(path) {
            None => true,
            Some(OnDisk::Free(path)) => native::files::is_readable(&path),
            Some(file) => file.open(false).is_ok(),
        }
}

fn kind_of_type(kind: std::fs::FileType) -> FileKind {
    if kind.is_file() {
        FileKind::Regular { executable: false }
    } else if kind.is_dir() {
        FileKind::Dir
    } else if kind.is_symlink() {
        FileKind::Link
    } else {
        FileKind::Other
    }
}

/// The names in a folder with their kinds, in no order.
pub fn read_dir(path: &[u8]) -> Result<Vec<(Vec<u8>, FileKind)>> {
    enum Names {
        Free(std::fs::ReadDir),
        Below(native::below::Names),
    }
    let names = own(path, |folder| match folder {
        OnDisk::Free(path) => std::fs::read_dir(path_of(path)).map(Names::Free),
        OnDisk::Below(folder) => folder.list().map(Names::Below),
    })?;
    match names {
        None => Ok(host::list(path)?.into_iter().map(|(name, kind)| (name, kind_of_host(kind))).collect()),
        Some(Names::Below(names)) => all_names(names.map(|entry| entry.map(|(name, mode)| (name, kind_of(mode))))),
        Some(Names::Free(names)) => all_names(names.map(|entry| {
            let entry = entry?;
            let kind = kind_of_type(entry.file_type()?);
            Ok((entry.file_name().into_vec(), kind))
        })),
    }
}

fn all_names(names: impl Iterator<Item = Result<(Vec<u8>, FileKind)>>) -> Result<Vec<(Vec<u8>, FileKind)>> {
    let mut entries = Vec::new();
    let mut pace = Pace::default();
    for entry in names {
        if !pace.goes_on(300) {
            return Err(ErrorKind::Interrupted.into());
        }
        entries.push(entry?);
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
    use crate::padded::Text;

    #[test]
    fn huge_pages_end_when_the_system_needs_long_for_them() {
        // Whether the last of these looks is slow, each with the new MiB and the milliseconds since the one before.
        let ends_slow = |looks: &[(isize, u64)]| {
            let (mut last, mut bytes, mut time) = (Growth::default(), 0usize, Duration::ZERO);
            let slow = looks.iter().map(|&(more, milliseconds)| {
                bytes = bytes.saturating_add_signed(more << 20);
                time += Duration::from_millis(milliseconds);
                last.is_slow(bytes, time)
            });
            slow.last() == Some(true)
        };
        assert!(ends_slow(&[(32, 384)]));
        assert!(ends_slow(&[(4, 48); 5]));
        // Files at the start, collections, and small pages
        assert!(!ends_slow(&[(24, 120), (32, 7), (24, 120)]));
        assert!(!ends_slow(&[(100, 60), (-90, 9), (90, 60), (-90, 9), (90, 60)]));
        assert!(!ends_slow(&[(32, 20); 1000]));
    }

    #[test]
    fn a_part_of_the_memory_is_never_all_of_it() {
        assert!(part_of_memory(usize::MAX, 50) <= usize::MAX / 2);
        assert_eq!(part_of_memory(1, 50), 1);
    }

    #[test]
    fn what_a_collection_left_empty_is_free_for_helpers() {
        let (_lock, _vm) = crate::testing::vm();
        const MORE: usize = 1 << 30;
        let own = private_bytes().expect("a number") + MORE;
        *LAST_QUESTION.lock().unwrap() = Some(Instant::now() + Duration::from_secs(1000));
        ALL_MEMORY.store(own / 4 * 5, Ordering::Relaxed);
        note_touched(0);
        let is_full = is_memory_after(Full::ForHelpers, MORE);
        note_touched(crate::ahead::heap_bytes() + own / 2);
        let is_full_with_room = is_memory_after(Full::ForHelpers, MORE);
        note_touched(0);
        ALL_MEMORY.store(usize::MAX, Ordering::Relaxed);
        *LAST_QUESTION.lock().unwrap() = None;
        assert!(is_full && !is_full_with_room);
    }

    #[test]
    fn a_thread_cleans_the_part_that_it_takes() {
        const START: usize = 64 << 20;
        let (_lock, heap) = crate::testing::heap();
        let room = heap.rooms().0;
        let take = || Part::Objects.take(1, room).expect("a part");
        let words =
            |(start, end)| unsafe { std::slice::from_raw_parts_mut(pointer(start) as *mut u64, (end - start) / 8) };
        Part::Objects.free_after(START);
        let first = take();
        assert_eq!(first.0, Part::Objects.first() + START);
        words(first).fill(1);
        Part::Objects.free_after(START);
        Part::Objects.note_old(first.1 - 8);
        assert_eq!(take(), first);
        let (last, others) = words(first).split_last().expect("words");
        assert!(others.iter().all(|&word| word == 0) && *last == 1, "only what was old");
    }

    #[test]
    fn a_large_file_can_give_its_memory_back() {
        let file = std::env::temp_dir().join(format!("large-{}", std::process::id()));
        let expected = b"some text ".repeat(LARGE_FILE / 5);
        std::fs::write(&file, &expected).unwrap();
        let path = file.as_os_str().as_bytes();
        let mut texts = Texts::new().unwrap();
        let read = texts.read(path, true, true).unwrap();
        assert!(!read.is_stored && read.map.is_none());
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(STORE_TIME as u64);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        assert!(!texts.read(path, false, true).unwrap().is_stored);
        let read = texts.read(path, true, true).unwrap();
        assert!(read.is_stored && read.text.bytes() == expected);
        let mut longer = std::fs::File::options().append(true).open(&file).unwrap();
        std::io::Write::write_all(&mut longer, b"more").unwrap();
        read.map.expect("a map").let_go();
        assert!(read.text.bytes() == expected && read.text.byte(expected.len()) == 0);
        assert!(SourceText::kept(texts.keep(b"small")).map.is_none());
        std::fs::remove_file(&file).unwrap();
    }
}
