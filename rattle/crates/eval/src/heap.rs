//! Objects and thunks in one region at a fixed address. Nothing is freed, and nothing moves.
//!
//! With several threads, each one makes its objects in parts of its own. See `par.rs`.
//!
//! An object starts with a header `kind:8 | x:24`, the kind in the low byte. Offsets are in words:
//!
//! | Kind | x | +1 | +2 and more |
//! |---|---|---|---|
//! | `Set` | origin | shape | slots |
//! | `List` | length | item 0 | items. If `x` is `LONG_LIST`, the length is at +1 and item 0 at +2. See `views.rs` for others |
//! | `Lambda` | body | frame word | |
//! | `Str` | 0 or flags | context | length, bytes. With the flag `VIEW`, the owner and the place of the bytes: see `views.rs` |
//! | `Path` | 0 | 0 | length, bytes |
//! | `Float` | 0 | 0 | `f64` |
//! | `Big` | 0 | 0 | `i64`, outside of the range of small integers |
//! | `Pap` | argument count | function word | arguments |
//! | `Frame` | slot count | outer frame word | slots |
//! | `Mapped` | origin | shape | slots, then function cell and source set, or frame and literal |
//! | `Overlay` | origin | shape or `NO_SHAPE` | flat set or 0, sum of the sizes, layer count, layers |
//! | `Buffer` | 1 for items, 0 for bytes | capacity | start and end of what is in use, content. It is no value. See `views.rs` |
//!
//! A thunk has a state word, and at +1 the value, the frame, the function cell or the error number. See `state`.
//!
//! A debug build knows where each object and each thunk starts, and checks each word that these functions get.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::par::{self, Team};
use crate::sym::Syms;
use crate::sys::{self, LARGE_WORDS, OBJECT_START, Part, Region};
use crate::team::Caches;
use crate::word::*;

mod views;
use views::{FIRST_SPECIAL, LONG_LIST, VIEW};

/// The state word of a thunk. The two low bits tell the kind of state.
pub mod state {
    /// Any other thunk with these low bits is done, too.
    pub const DONE: u32 = 0;
    /// `body << 2 | CODE`, then the frame.
    pub const CODE: u32 = 1;
    /// `body << 2 | BUSY`: a control record waits for the result.
    pub const BUSY: u32 = 2;
    /// `n << 2 | APPLY`, then the function cell and n argument cells.
    pub const APPLY: u32 = 3;
    /// Done with a value whose identity Nix can see, so a slot keeps the thunk word.
    pub const DONE_CELL: u32 = 4;
    /// In a thunk that is done: a helper finished it, and the main thread has not used its value yet. The bits after this one have
    /// the height of the evaluation. See `height.rs`.
    pub const EARLY: u32 = 8;
    /// Marks an application that runs: `BUSY_APPLY | n << 2 | BUSY`.
    pub const BUSY_APPLY: u32 = 1 << 31;
    /// Then the number of the error. A body number has 24 bits, so no busy thunk looks like this.
    pub const FAILED: u32 = 0x4000_0002;
}

/// What a thunk without a value has to do.
#[derive(Clone, Copy)]
pub(crate) struct Recipe((u32, Word));

/// A thunk that is not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pending {
    Code,
    /// Also one that runs now. Nix does not mark it.
    Application,
    /// It needs its own value.
    Busy,
    Failed,
}

/// The place of the slots of a set, a frame or a partial application.
pub const SLOTS: usize = 2;
const STRING_BYTES: usize = 3;
/// In the header of a string: `+` made it from a set, so a path on the right side is not copied to the store.
const FROM_SET: u32 = 1;

#[inline(always)]
pub(crate) fn at(w: Word) -> *mut u32 {
    sys::pointer(BASE.wrapping_add((w as usize).wrapping_mul(8))) as *mut u32
}

/// The word of an object, a thunk or a frame.
#[inline(always)]
pub(crate) fn word_of(p: *mut u32) -> Word {
    (p.addr().wrapping_sub(BASE) >> 3) as u32
}

#[inline(always)]
pub(crate) fn header(kind: Kind, x: u32) -> u32 {
    kind as u32 | x << 8
}

#[inline(always)]
pub(crate) unsafe fn kind_at(p: *mut u32) -> u32 {
    unsafe { *p & 0xFF }
}

/// Writes two words at once.
#[inline(always)]
pub(crate) unsafe fn write_pair(p: *mut u32, low: u32, high: u32) {
    unsafe {
        *p = low;
        *p.add(1) = high;
    }
}

#[inline(always)]
pub(crate) unsafe fn read_pair(p: *mut u32) -> (u32, u32) {
    let both = unsafe { (p as *const u64).read() };
    (both as u32, (both >> 32) as u32)
}

/// The state of a thunk and its second word, or the first two words of a set. With `MANY`, another thread can write them now.
#[inline(always)]
pub(crate) unsafe fn read_shared<const MANY: bool>(p: *mut u32) -> (u32, u32) {
    if !MANY {
        return unsafe { read_pair(p) };
    }
    let both = unsafe { par::read_both(p) };
    (both as u32, (both >> 32) as u32)
}

#[inline(always)]
pub(crate) fn both(low: u32, high: u32) -> u64 {
    low as u64 | (high as u64) << 32
}

/// Copies `count` words, and at most 7 words more. So the words after them must be free: in an object that is new, or on the
/// operand stack. Another thread can write the words more in `from`, but nobody uses what they become in `to`.
#[inline(always)]
pub(crate) unsafe fn copy_words(from: *const Word, to: *mut Word, count: usize) {
    type Lane = std::mem::MaybeUninit<[Word; 8]>;
    // Most copies are short. As a simple loop, this would become a call of the general copy.
    unsafe {
        if cfg!(feature = "sanitize") {
            return std::ptr::copy_nonoverlapping(from, to, count);
        }
        (to as *mut Lane).write_unaligned((from as *const Lane).read_unaligned());
        if count > 8 {
            std::ptr::copy_nonoverlapping(from.add(8), to.add(8), count - 8);
        }
    }
}

/// Counters for the `stats` feature.
#[derive(Clone, Default, Debug)]
pub struct Counts {
    /// How often each run of three operations in the code started. See `Code::operations_at`.
    pub operations: std::collections::BTreeMap<[u8; 3], u64>,
    pub thunks: u64,
    pub applications: u64,
    pub sets: u64,
    pub frames: u64,
    pub promoted: u64,
    pub updates: u64,
    pub overlays: u64,
    pub cache_misses: u64,
    /// The steps of `Vm::transfer`, by `Next`.
    pub steps: [u64; 6],
    /// The records that `Vm::transfer` ends, by `record`. The last count is for thunks.
    pub records: [u64; 8],
}

#[macro_export]
macro_rules! count {
    ($counter:expr) => {
        #[cfg(feature = "stats")]
        {
            $counter += 1;
        }
    };
}

/// A bit for each 8 bytes of an area: whether something starts there. Only debug builds use it.
struct Starts {
    first: Word,
    bits: Vec<u64>,
    /// Other threads have made things in the area, so nothing is known about a bit that is not set.
    has_others: bool,
}

impl Starts {
    fn new(first: Word) -> Starts {
        Starts { first, bits: Vec::new(), has_others: par::is_on() }
    }

    fn add(&mut self, w: Word) {
        let i = (w - self.first) as usize;
        if i / 64 >= self.bits.len() {
            self.bits.resize(i / 64 + 1, 0);
        }
        self.bits[i / 64] |= 1 << (i % 64);
    }

    fn has(&self, w: Word) -> bool {
        let i = w.wrapping_sub(self.first) as usize;
        self.has_others || self.bits.get(i / 64).is_some_and(|bits| bits >> (i % 64) & 1 != 0)
    }
}

/// How many texts the heap can find again.
const RECENT_TEXTS: usize = 1 << 14;

pub(crate) fn no_texts() -> Vec<Word> {
    vec![0; RECENT_TEXTS]
}

/// The memory for a shorter text is not worth a search.
const LEAST_SHARED: usize = 24;

/// A hash of the context, the length and some of the bytes of a text object with at least 8 bytes.
unsafe fn sample(text: *const u32) -> u32 {
    const PLACES: usize = 4;
    unsafe {
        let len = *text.add(2) as usize;
        let bytes = text.add(STRING_BYTES) as *const u8;
        let mut state = (*text.add(1) as u64) << 32 | len as u64;
        for i in 0..=PLACES {
            let word = (bytes.add((len - 8) * i / PLACES) as *const u64).read_unaligned();
            state = (state.rotate_left(23) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
        (state >> 32) as u32
    }
}

unsafe fn is_same_text(a: *const u32, b: *const u32) -> bool {
    unsafe {
        let len = *a.add(2);
        let bytes = |text: *const u32| std::slice::from_raw_parts(text.add(STRING_BYTES) as *const u8, len as usize);
        views::is_same_header(*a, *b) && *a.add(1) == *b.add(1) && len == *b.add(2) && bytes(a) == bytes(b)
    }
}

/// The parts of the heap that a thread fills. A thread that sleeps has none, so another one can go on with them.
#[derive(Default)]
pub struct Area {
    objects: Space,
    thunks: Space,
    pub(crate) caches: Caches,
}

/// Addresses in one of the two areas.
#[derive(Clone, Copy)]
struct Space {
    next: usize,
    /// After this address, a thread looks for more room. It is some way before the end.
    limit: usize,
    end: usize,
}

impl Default for Space {
    /// It has no room, and `next` lies after its limit.
    fn default() -> Space {
        Space { next: 8, limit: 0, end: 0 }
    }
}

impl Space {
    fn new((next, end): (usize, usize)) -> Space {
        Space { next, limit: end - 4 * SMALL_WORDS, end }
    }
}

pub struct Heap {
    hp: *mut u32,
    tp: *mut u32,
    /// `Space::limit` and `Space::end` of both areas.
    object_limit: usize,
    object_end: usize,
    thunk_limit: usize,
    thunk_end: usize,
    /// `None` in a helper thread.
    region: Option<Region>,
    /// `None` in the main thread.
    team: Option<Team>,
    /// The bits that are 0 in the state of a thunk whose value this thread can use at once. See `height.rs`.
    unsettled: u32,
    /// The bytes for objects and for thunks.
    rooms: (usize, usize),
    /// The main thread stops if all threads have taken so many bytes. See `start_guess`.
    guess_limit: usize,
    /// The bytes of the parts that a helper took for its task.
    task_bytes: usize,
    /// The frame of a file: no slots, no outer frame.
    pub root_frame: Word,
    pub counts: Counts,
    /// The last texts, by their `sample`, or 0. See `team::Caches`.
    pub(crate) recent_texts: Vec<Word>,
    objects: Starts,
    thunks: Starts,
}

/// Something with fewer words fits between `Space::limit` and `Space::end`.
const SMALL_WORDS: usize = 1 << 18;
const FIRST_OBJECT: Word = (OBJECT_START / 8) as Word;

/// Each task of a helper may have so much memory.
const LEAST_SHARE: usize = 512 << 20;
/// The bytes of the parts that the main thread took.
static MAIN_BYTES: AtomicUsize = AtomicUsize::new(0);
/// The bytes of the parts for tasks that needed too much memory.
static LOST_BYTES: AtomicUsize = AtomicUsize::new(0);

impl Heap {
    pub fn new() -> std::io::Result<Heap> {
        let region = Region::new()?;
        MAIN_BYTES.store(0, Ordering::Relaxed);
        LOST_BYTES.store(0, Ordering::Relaxed);
        let mut heap = Heap::empty(region.rooms());
        heap.region = Some(region);
        if !par::is_on() {
            heap.take_all();
        }
        let root = heap.alloc(2);
        unsafe { write_pair(root, header(Kind::Frame, 0), 0) };
        heap.root_frame = word_of(root);
        Ok(heap)
    }

    /// The heap of a helper thread. Its first part comes from the thread that wakes it.
    pub fn again(&self, team: Team) -> Heap {
        const HEIGHT: u32 = !(2 * state::EARLY - 1);
        Heap { root_frame: self.root_frame, team: Some(team), recent_texts: Vec::new(), unsettled: 3 | HEIGHT, ..Heap::empty(self.rooms) }
    }

    /// For something that has no room. Perhaps nobody needs what a helper makes, so only the main thread ends the program.
    #[cold]
    #[inline(never)]
    fn end(&mut self, what: &str) -> ! {
        if let Some(team) = &mut self.team
            && par::holds_no_lock()
        {
            team.leave();
        }
        sys::exit_full(what)
    }

    fn empty(rooms: (usize, usize)) -> Heap {
        Heap {
            hp: at(FIRST_OBJECT),
            tp: at(FIRST_THUNK),
            object_limit: 0,
            object_end: 0,
            thunk_limit: 0,
            thunk_end: 0,
            region: None,
            team: None,
            unsettled: 3 | state::EARLY,
            rooms,
            guess_limit: usize::MAX,
            task_bytes: 0,
            root_frame: 0,
            counts: Counts::default(),
            recent_texts: no_texts(),
            objects: Starts::new(FIRST_OBJECT),
            thunks: Starts::new(FIRST_THUNK),
        }
    }

    /// The stacks of the main thread.
    pub fn stacks(&self) -> sys::Stacks {
        self.region.as_ref().expect("the heap of the main thread").stacks()
    }

    /// This thread goes on alone, with all the room that is left.
    pub(crate) fn take_all(&mut self) {
        let all = |part: Part, room: usize| part.take_rest(room).unwrap_or_else(|| sys::exit_full("heap"));
        self.set_objects(Space::new(all(Part::Objects, self.rooms.0)));
        self.set_thunks(Space::new(all(Part::Thunks, self.rooms.1)));
    }

    /// Gives the parts away. After this, the thread can make nothing before `set_area`.
    pub(crate) fn take_area(&mut self) -> Area {
        let area = Area {
            objects: Space { next: self.hp.addr(), limit: self.object_limit, end: self.object_end },
            thunks: Space { next: self.tp.addr(), limit: self.thunk_limit, end: self.thunk_end },
            caches: Caches::default(),
        };
        (self.object_limit, self.object_end, self.thunk_limit, self.thunk_end) = (0, 0, 0, 0);
        area
    }

    pub(crate) fn set_area(&mut self, area: Area) {
        self.set_objects(area.objects);
        self.set_thunks(area.thunks);
    }

    fn set_objects(&mut self, space: Space) {
        self.hp = sys::pointer(space.next) as *mut u32;
        (self.object_limit, self.object_end) = (space.limit, space.end);
    }

    fn set_thunks(&mut self, space: Space) {
        self.tp = sys::pointer(space.next) as *mut u32;
        (self.thunk_limit, self.thunk_end) = (space.limit, space.end);
    }

    /// Takes new parts if those of this thread are nearly full. This is the only place that looks at the limits of the heap
    /// between two steps of an evaluation. False: there is no part for a helper, or the main thread is over the limit of a guess. So
    /// the thread has to give up.
    #[inline(always)]
    pub(crate) fn keep_room(&mut self, is_helper: bool) -> bool {
        if self.hp.addr() <= self.object_limit && self.tp.addr() <= self.thunk_limit {
            return true;
        }
        self.take_parts(is_helper)
    }

    /// The main thread evaluates something now that Nix perhaps does not evaluate, and it may have no end. So it stops when it has
    /// made more than everything before. The caller gives the result back to `end_guess`.
    pub(crate) fn start_guess(&mut self) -> usize {
        const LEAST: usize = 256 << 20;
        let taken = Part::Objects.taken() + Part::Thunks.taken();
        let limit = self.guess_limit.min(taken + taken.max(LEAST));
        std::mem::replace(&mut self.guess_limit, limit)
    }

    pub(crate) fn end_guess(&mut self, before: usize) {
        self.guess_limit = before;
    }

    /// For a helper, before it takes a task.
    pub(crate) fn start_task(&mut self) {
        self.task_bytes = 0;
        self.check_share();
    }

    fn check_share(&self) -> bool {
        let is_over = self.is_over_share();
        if is_over && let Some(team) = &self.team {
            team.stop_task();
        }
        !is_over
    }

    /// The next tasks can need the same value, so they get less memory.
    pub(crate) fn give_up_task(&mut self) {
        if self.is_over_share() {
            LOST_BYTES.fetch_add(self.task_bytes, Ordering::Relaxed);
        }
    }

    /// Perhaps nobody needs the value of a task. So it may not take more memory than all that the main thread did, except if
    /// the main thread waits for it.
    fn is_over_share(&self) -> bool {
        let share = MAIN_BYTES.load(Ordering::Relaxed).max(LEAST_SHARE);
        let is_over = self.task_bytes + LOST_BYTES.load(Ordering::Relaxed) > share;
        is_over && self.team.as_ref().is_some_and(|team| !team.has_waiting_main())
    }

    fn note_part(&mut self, (start, end): (usize, usize)) {
        if self.team.is_none() {
            MAIN_BYTES.fetch_add(end - start, Ordering::Relaxed);
        } else {
            self.task_bytes += end - start;
            self.check_share();
        }
    }

    /// The last parts are for the main thread, and for what a helper makes before its next call of `keep_room`.
    #[cold]
    #[inline(never)]
    fn take_parts(&mut self, is_helper: bool) -> bool {
        const KEPT: usize = 16;
        let is_short = |part: Part, room: usize| part.taken() + KEPT * part.step() > room;
        if is_helper && (is_short(Part::Objects, self.rooms.0) || is_short(Part::Thunks, self.rooms.1)) {
            return false;
        }
        if !is_helper && Part::Objects.taken() + Part::Thunks.taken() > self.guess_limit {
            return false;
        }
        if is_helper && !self.check_share() {
            return false;
        }
        if self.hp.addr() > self.object_limit {
        self.more_objects(0);
    }
        if self.tp.addr() > self.thunk_limit {
            self.more_thunks(0);
        }
        true
    }

    /// A new part with room for so many words.
    #[cold]
    #[inline(never)]
    fn more_objects(&mut self, words: usize) {
        if words * 4 > self.object_end.saturating_sub(self.hp.addr()) || self.hp.addr() > self.object_limit {
            let least = words * 4 + 8 * SMALL_WORDS;
            let part = Part::Objects.take(least, self.rooms.0).unwrap_or_else(|| self.end("heap"));
            if self.team.is_some() && self.object_end == 0 {
                sys::start_small(part.0);
            }
            self.set_objects(Space::new(part));
            self.note_part(part);
        }
    }

    /// As `more_objects`.
    #[cold]
    #[inline(never)]
    fn more_thunks(&mut self, words: usize) {
        if words * 4 > self.thunk_end.saturating_sub(self.tp.addr()) || self.tp.addr() > self.thunk_limit {
            let least = words * 4 + 8 * SMALL_WORDS;
            let part = Part::Thunks.take(least, self.rooms.1).unwrap_or_else(|| self.end("heap"));
            if self.team.is_some() && self.thunk_end == 0 {
                sys::start_small(part.0);
            }
            self.set_thunks(Space::new(part));
            self.note_part(part);
        }
    }

    /// Bytes of objects and of thunks. With several threads, these are the bytes of all parts that a thread took.
    pub fn used(&self) -> (usize, usize) {
        let rest = (self.object_end.saturating_sub(self.hp.addr()), self.thunk_end.saturating_sub(self.tp.addr()));
        (Part::Objects.taken() - rest.0, Part::Thunks.taken() - rest.1)
    }

    /// Bytes of all objects and thunks.
    #[inline(always)]
    pub fn bytes(&self) -> usize {
        let (objects, thunks) = self.used();
        objects + thunks
    }

    /// Room for an object. The caller fills all of it before the next allocation or force.
    #[inline(always)]
    pub(crate) fn alloc(&mut self, words: usize) -> *mut u32 {
        if words >= SMALL_WORDS || self.hp.addr() > self.object_limit {
            self.more_objects(words);
        }
        self.alloc_here(words)
    }

    /// As `alloc`, for the operations of `run`. With one thread, a guard lies at the end of the area, and an object with fewer
    /// than `LARGE_WORDS` words cannot jump over it.
    #[inline(always)]
    pub(crate) fn alloc_in<const MANY: bool>(&mut self, words: usize) -> *mut u32 {
        if MANY || words >= LARGE_WORDS { self.alloc(words) } else { self.alloc_here(words) }
    }

    #[inline(always)]
    fn alloc_here(&mut self, words: usize) -> *mut u32 {
        let object = self.hp;
        self.hp = unsafe { object.add((words + 1) & !1) };
        if cfg!(debug_assertions) {
            self.objects.add(word_of(object));
        }
        object
    }

    /// Room for a thunk with so many words. The next `alloc_thunk` or `new_thunk` takes it.
    #[inline(always)]
    pub(crate) fn thunk_room(&mut self, words: usize) {
        if words >= SMALL_WORDS || self.tp.addr() > self.thunk_limit {
            self.more_thunks(words);
        }
    }

    /// A thunk that nobody has forced.
    pub fn thunk(&mut self, body: BodyId, frame: Word) -> Word {
        self.thunk_room(2);
        self.new_thunk(body << 2 | state::CODE, frame)
    }

    /// `state` is `body << 2 | CODE`. The caller has looked for room.
    #[inline(always)]
    pub(crate) fn new_thunk(&mut self, state: u32, frame: Word) -> Word {
        debug_assert!(state & 3 == state::CODE);
        crate::count!(self.counts.thunks);
        let thunk = self.tp;
        unsafe {
            self.tp = thunk.add(2);
            write_pair(thunk, state, frame);
        }
        self.thunk_word(thunk)
    }

    /// A thunk that applies `f` to `args`.
    #[inline]
    pub fn app(&mut self, f: Word, args: &[Word]) -> Word {
        crate::count!(self.counts.applications);
        self.thunk_room(2 + args.len());
        let thunk = self.tp;
        unsafe {
            self.tp = thunk.add((2 + args.len() + 1) & !1);
            write_pair(thunk, (args.len() as u32) << 2 | state::APPLY, f);
            for (i, &arg) in args.iter().enumerate() {
                *thunk.add(2 + i) = arg;
            }
        }
        self.thunk_word(thunk)
    }

    /// The function and the arguments of a call that is not done.
    pub fn busy_call(&self, busy: Word) -> Option<(Word, Vec<Word>)> {
        let thunk = at(busy);
        let (state, function) = unsafe { read_shared::<true>(thunk) };
        if !par::is_busy(state) || state & state::BUSY_APPLY == 0 {
            return None;
        }
        let count = par::argument_count(state);
        Some((function, (0..count as usize).map(|i| unsafe { *thunk.add(2 + i) }).collect()))
    }

    #[inline(always)]
    fn thunk_word(&mut self, thunk: *mut u32) -> Word {
        if cfg!(debug_assertions) {
            debug_assert!(self.tp.addr() <= self.thunk_end);
            self.thunks.add(word_of(thunk));
        }
        word_of(thunk)
    }

    /// The address of an object. In a debug build, this fails if no object starts there.
    #[inline(always)]
    pub(crate) fn object(&self, w: Word) -> *mut u32 {
        debug_assert!(is_obj(w) && self.objects.has(w), "no object starts at the word {w:#x}");
        at(w)
    }

    /// The value of a thunk that is done.
    #[inline(always)]
    pub fn done(&self, cell: Word) -> Option<Word> {
        if !is_thunk(cell) {
            return Some(cell);
        }
        debug_assert!(self.thunks.has(cell), "no thunk starts at the word {cell:#x}");
        let (state, value) = unsafe { read_shared::<true>(at(cell)) };
        if state & 3 == state::DONE { Some(value) } else { None }
    }

    /// As `done`, for a use of the value. `None` also if this thread has to look at the height: then `Vm::force` gives the value.
    #[inline(always)]
    pub fn settled(&self, cell: Word) -> Option<Word> {
        if !is_thunk(cell) {
            return Some(cell);
        }
        debug_assert!(self.thunks.has(cell), "no thunk starts at the word {cell:#x}");
        let (state, value) = unsafe { read_shared::<true>(at(cell)) };
        if state & self.unsettled == 0 { Some(value) } else { None }
    }

    /// See `state::EARLY`.
    pub(crate) fn is_early(&self, cell: Word) -> bool {
        // SAFETY: the address of a thunk.
        is_thunk(cell) && {
            let state = unsafe { par::read(at(cell)) };
            state & 3 == state::DONE && state & state::EARLY != 0
        }
    }

    /// Nix perhaps does not evaluate this thunk, which has a value now.
    pub(crate) fn make_early(&mut self, cell: Word) {
        assert!(is_thunk(cell));
        unsafe {
            let state = par::read(at(cell));
            assert!(state & 3 == state::DONE);
            par::publish(at(cell), state | state::EARLY);
        }
    }

    /// The body of a thunk that nobody has forced.
    pub(crate) fn waiting_body(&self, cell: Word) -> Option<BodyId> {
        if !is_thunk(cell) {
            return None;
        }
        let (state, _) = unsafe { read_shared::<true>(at(cell)) };
        if state & 3 == state::CODE { Some(state >> 2) } else { None }
    }

    /// The body of a thunk that runs. An application can run a second time inside of itself, and that one can have failed.
    pub(crate) fn busy_body(&self, thunk: Word) -> Option<BodyId> {
        let state = unsafe { par::read(at(thunk)) };
        (par::is_busy(state) && state & state::BUSY_APPLY == 0).then(|| par::unclaimed(state) >> 2)
    }

    /// Whether a thunk is the application of a function that runs.
    pub(crate) fn is_applying(&self, thunk: Word) -> bool {
        assert!(is_thunk(thunk));
        unsafe { par::read(at(thunk)) & state::BUSY_APPLY != 0 }
    }

    /// A slot of the frame of a thunk that nobody has forced.
    pub(crate) fn slot_of_waiting(&self, cell: Word, slot: u32) -> Option<Word> {
        self.waiting_body(cell)?;
        unsafe {
            let (state, frame) = read_shared::<true>(at(cell));
            if state & 3 != state::CODE {
                return None;
            }
            assert!(slot < *at(frame) >> 8);
            Some(par::read(at(frame).add(SLOTS + slot as usize)))
        }
    }

    pub(crate) fn recipe(&self, cell: Word) -> Recipe {
        assert!(self.waiting_body(cell).is_some());
        // SAFETY: the address of a thunk.
        Recipe(unsafe { read_pair(at(cell)) })
    }

    /// Makes a thunk as it was. Nobody may have seen its value, and no helper may exist.
    pub(crate) fn set_recipe(&mut self, cell: Word, Recipe((state, frame)): Recipe) {
        assert!(is_thunk(cell) && !par::has_helpers());
        // SAFETY: the address of a thunk.
        unsafe { write_pair(at(cell), state, frame) };
    }

    /// What a cell without a value is.
    pub fn pending(&self, cell: Word) -> Pending {
        match unsafe { par::read(at(cell)) } {
            state::FAILED => Pending::Failed,
            state if state & state::BUSY_APPLY != 0 => Pending::Application,
            state if state & (3 | state::BUSY_APPLY) == state::BUSY => Pending::Busy,
            state if state & 3 != state::CODE => Pending::Application,
            _ => Pending::Code,
        }
    }

    /// `None` for an immediate word.
    #[inline(always)]
    pub fn kind(&self, w: Word) -> Option<Kind> {
        if !is_obj(w) {
            return None;
        }
        let kind = unsafe { kind_at(self.object(w)) } as u8;
        debug_assert!((Kind::Set as u8..=Kind::Buffer as u8).contains(&kind), "word {w:x} has kind {kind}");
        Some(unsafe { std::mem::transmute::<u8, Kind>(kind) })
    }

    #[inline(always)]
    pub(crate) fn is_kind(&self, w: Word, kind: Kind) -> bool {
        is_obj(w) && unsafe { kind_at(self.object(w)) } == kind as u32
    }

    #[inline]
    pub fn int(&mut self, i: i64) -> Word {
        match small_int_word(i) {
            Some(word) => word,
            None => self.wide(Kind::Big, i as u64),
        }
    }

    pub fn float(&mut self, f: f64) -> Word {
        self.wide(Kind::Float, f.to_bits())
    }

    fn wide(&mut self, kind: Kind, bits: u64) -> Word {
        let object = self.alloc(4);
        unsafe {
            write_pair(object, header(kind, 0), 0);
            (object.add(2) as *mut u64).write(bits);
        }
        word_of(object)
    }

    #[inline(always)]
    unsafe fn wide_bits(&self, w: Word) -> u64 {
        unsafe { (at(w).add(2) as *const u64).read() }
    }

    #[inline]
    pub fn as_int(&self, w: Word) -> Option<i64> {
        if is_small_int(w) {
            Some(small_int(w))
        } else if self.is_kind(w, Kind::Big) {
            Some(unsafe { self.wide_bits(w) } as i64)
        } else {
            None
        }
    }

    pub fn as_float(&self, w: Word) -> Option<f64> {
        if self.is_kind(w, Kind::Float) { Some(f64::from_bits(unsafe { self.wide_bits(w) })) } else { None }
    }

    /// The value of an integer or a float.
    pub fn as_number(&self, w: Word) -> Option<f64> {
        self.as_int(w).map(|i| i as f64).or_else(|| self.as_float(w))
    }

    fn text_object(&mut self, kind: Kind, x: u32, len: usize, context: CtxId) -> (Word, &mut [u8]) {
        if len > u32::MAX as usize {
            self.end("string");
        }
        let object = self.alloc(STRING_BYTES + len.div_ceil(4));
        unsafe {
            write_pair(object, header(kind, x), context);
            *object.add(2) = len as u32;
            (word_of(object), std::slice::from_raw_parts_mut(object.add(STRING_BYTES) as *mut u8, len))
        }
    }

    /// The last object made, or an older one with the same text. On a NixOS system, half of the memory for texts would hold a
    /// text again.
    #[inline(always)]
    fn shared(&mut self, text: Word) -> Word {
        let len = unsafe { *at(text).add(2) } as usize;
        if len < LEAST_SHARED { text } else { self.find_same(text) }
    }

    #[inline(never)]
    fn find_same(&mut self, text: Word) -> Word {
        let place = unsafe { sample(at(text)) } as usize % RECENT_TEXTS;
        let known = self.recent_texts[place];
        if known != 0 && unsafe { is_same_text(at(known), at(text)) } {
            self.hp = at(text);
            return known;
        }
        self.recent_texts[place] = text;
        text
    }

    pub fn string(&mut self, bytes: &[u8], context: CtxId) -> Word {
        let (word, room) = self.text_object(Kind::Str, 0, bytes.len(), context);
        room.copy_from_slice(bytes);
        self.shared(word)
    }

    /// `fill` writes all bytes.
    pub fn string_with(&mut self, len: usize, context: CtxId, fill: impl FnOnce(&mut [u8])) -> Word {
        let (word, room) = self.text_object(Kind::Str, 0, len, context);
        fill(room);
        self.shared(word)
    }

    /// The text of a set that is the first operand of `+`. Only `Vm::add` reads the mark, and it never returns this object.
    pub fn string_from_set(&mut self, bytes: &[u8], context: CtxId) -> Word {
        let (word, room) = self.text_object(Kind::Str, FROM_SET, bytes.len(), context);
        room.copy_from_slice(bytes);
        word
    }

    pub fn is_from_set(&self, w: Word) -> bool {
        is_obj(w) && unsafe { *self.object(w) } == header(Kind::Str, FROM_SET)
    }

    pub fn path(&mut self, bytes: &[u8]) -> Word {
        let (word, room) = self.text_object(Kind::Path, 0, bytes.len(), 0);
        room.copy_from_slice(bytes);
        word
    }

    #[inline(always)]
    unsafe fn text_at(&self, w: Word) -> &[u8] {
        unsafe {
            let object = at(w);
            let is_view = *object & VIEW << 8 != 0;
            let bytes = if is_view { views::bytes_of_view(object) } else { object.add(STRING_BYTES) as *const u8 };
            std::slice::from_raw_parts(bytes, *object.add(2) as usize)
        }
    }

    /// The bytes and the context of a string.
    #[inline(always)]
    pub fn str<'h>(&'h self, y: &'h Syms, w: Word) -> Option<(&'h [u8], CtxId)> {
        if is_symbol(w) {
            Some((y.text(word_sym(w)), 0))
        } else if self.is_kind(w, Kind::Str) {
            Some(unsafe { (self.text_at(w), *at(w).add(1)) })
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn is_string(&self, w: Word) -> bool {
        is_symbol(w) || self.is_kind(w, Kind::Str)
    }

    /// The context of a string, or 0.
    #[inline(always)]
    pub fn context(&self, w: Word) -> CtxId {
        if self.is_kind(w, Kind::Str) { unsafe { *at(w).add(1) } } else { 0 }
    }

    pub fn as_path(&self, w: Word) -> Option<&[u8]> {
        if self.is_kind(w, Kind::Path) { Some(unsafe { self.text_at(w) }) } else { None }
    }

    pub fn list(&mut self, items: &[Word]) -> Word {
        self.list_with(items.len(), |room| room.copy_from_slice(items))
    }

    /// `fill` writes all items. It cannot allocate, because the heap is borrowed.
    #[inline]
    pub fn list_with(&mut self, n: usize, fill: impl FnOnce(&mut [Word])) -> Word {
        if n == 0 {
            return EMPTY_LIST;
        }
        let (word, items) = self.new_list(n);
        fill(unsafe { std::slice::from_raw_parts_mut(items, n) });
        word
    }

    /// `make` gives the items, first to last. It can allocate, but it cannot run code.
    #[inline]
    pub fn list_of(&mut self, n: usize, mut make: impl FnMut(&mut Heap, usize) -> Word) -> Word {
        if n == 0 {
            return EMPTY_LIST;
        }
        let (word, items) = self.new_list(n);
        for i in 0..n {
            let item = make(self, i);
            unsafe { *items.add(i) = item };
        }
        word
    }

    /// The bytes of a string or a path that is no symbol. This does not borrow the symbols.
    #[inline(always)]
    pub fn text_of_object(&self, w: Word) -> &[u8] {
        assert!(self.is_kind(w, Kind::Str) || self.is_kind(w, Kind::Path));
        unsafe { self.text_at(w) }
    }

    /// The bytes of a string or a path.
    #[inline(always)]
    pub fn text_of<'h>(&'h self, y: &'h Syms, w: Word) -> &'h [u8] {
        if is_symbol(w) {
            return y.text(word_sym(w));
        }
        self.text_of_object(w)
    }

    /// Item `i` of a list. Use this in a loop that calls functions, because `items` borrows the heap.
    #[inline(always)]
    pub fn item(&self, list: Word, i: usize) -> Word {
        self.items(list).expect("a list")[i]
    }

    /// Puts the value of a thunk in its place in a list. `==` can tell a builtin function in a thunk from one without.
    pub fn shorten_item(&mut self, list: Word, i: usize) {
        let cell = self.item(list, i);
        // Another thread can read the list now.
        if !par::is_on()
            && is_thunk(cell)
            && let Some(value) = self.done(cell)
            && !is_obj(value)
            && !is_builtin(value)
        {
            let items = self.items(list).expect("a list").as_ptr();
            // SAFETY: `item` found an item at this place, and nobody holds a reference to the items here. A list that shares the
            // items has the same thunk there.
            unsafe { *items.cast_mut().add(i) = value };
        }
    }

    /// A list of `n > 0` items that the caller fills.
    #[inline(always)]
    pub(crate) fn new_list(&mut self, n: usize) -> (Word, *mut Word) {
        if n >= FIRST_SPECIAL as usize {
            return self.new_long_list(n);
        }
        let object = self.alloc(1 + n);
        unsafe {
            *object = header(Kind::List, n as u32);
            (word_of(object), object.add(1))
        }
    }

    #[cold]
    fn new_long_list(&mut self, n: usize) -> (Word, *mut Word) {
        if n > u32::MAX as usize {
            self.end("list");
        }
        let object = self.alloc(2 + n);
        unsafe {
            write_pair(object, header(Kind::List, LONG_LIST), n as u32);
            (word_of(object), object.add(2))
        }
    }

    /// The items of a list. It is an empty slice for `[ ]`.
    #[inline(always)]
    pub fn items(&self, w: Word) -> Option<&[Word]> {
        if self.is_kind(w, Kind::List) {
            let object = at(w);
            return Some(unsafe {
                let n = *object >> 8;
                let (items, n) = if n < FIRST_SPECIAL {
                    (object.add(1).cast_const(), n as usize)
                } else {
                    views::special_items(object)
                };
                std::slice::from_raw_parts(items, n)
            });
        }
        if w == EMPTY_LIST { Some(&[]) } else { None }
    }

    #[inline]
    pub fn is_list(&self, w: Word) -> bool {
        w == EMPTY_LIST || self.is_kind(w, Kind::List)
    }

    /// The body and the frame of a lambda.
    #[inline(always)]
    pub fn lambda(&self, w: Word) -> Option<(BodyId, Word)> {
        if !self.is_kind(w, Kind::Lambda) {
            return None;
        }
        let (header, frame) = unsafe { read_pair(at(w)) };
        Some((header >> 8, frame))
    }

    /// `header` is `header(Kind::Lambda, body)`.
    #[inline(always)]
    pub(crate) fn new_lambda<const MANY: bool>(&mut self, header: u32, frame: Word) -> Word {
        debug_assert!(header as u8 == Kind::Lambda as u8);
        let object = self.alloc_in::<MANY>(2);
        unsafe { write_pair(object, header, frame) };
        word_of(object)
    }

    /// `f` with too few arguments.
    pub fn partial(&mut self, f: Word, args: &[Word]) -> Word {
        let object = self.alloc(SLOTS + args.len());
        unsafe {
            write_pair(object, header(Kind::Pap, args.len() as u32), f);
            for (i, &arg) in args.iter().enumerate() {
                *object.add(SLOTS + i) = arg;
            }
        }
        word_of(object)
    }

    /// The function and the arguments of a partial application.
    pub fn as_partial(&self, w: Word) -> Option<(Word, &[Word])> {
        if !self.is_kind(w, Kind::Pap) {
            return None;
        }
        unsafe {
            let object = at(w);
            let args = std::slice::from_raw_parts(object.add(SLOTS), (*object >> 8) as usize);
            Some((*object.add(1), args))
        }
    }

    pub fn is_function(&self, w: Word) -> bool {
        is_builtin(w) || self.is_kind(w, Kind::Lambda) || self.is_kind(w, Kind::Pap)
    }

    /// Nix can see the identity of such a value, so a slot must not swap its cell for the value.
    #[inline(always)]
    pub fn keeps_cell(&self, w: Word) -> bool {
        if is_obj(w) {
            const PLAIN: u32 = 1 << Kind::Str as u32 | 1 << Kind::Path as u32 | 1 << Kind::Big as u32;
            return PLAIN.wrapping_shr(unsafe { kind_at(self.object(w)) }) & 1 == 0;
        }
        is_builtin(w)
    }
}

/// For `testing::check_heap`, in a debug build.
#[cfg(test)]
impl Heap {
    /// All objects with their words, in the order of their addresses.
    pub fn all_objects(&self) -> Vec<(Word, &[u32])> {
        self.all(&self.objects, self.hp)
    }

    pub fn all_thunks(&self) -> Vec<(Word, &[u32])> {
        self.all(&self.thunks, self.tp)
    }

    fn all(&self, starts: &Starts, end: *mut u32) -> Vec<(Word, &[u32])> {
        let end = word_of(end);
        let words: Vec<Word> = (starts.first..end).filter(|&w| starts.has(w)).collect();
        let ends = words.iter().skip(1).copied().chain([end]);
        let slice =
            |(&w, end): (&Word, Word)| (w, unsafe { std::slice::from_raw_parts(at(w), (end - w) as usize * 2) });
        words.iter().zip(ends).map(slice).collect()
    }

    pub fn is_object(&self, w: Word) -> bool {
        is_obj(w) && self.objects.has(w)
    }

    pub fn is_known_thunk(&self, w: Word) -> bool {
        self.thunks.has(w)
    }

    /// Whether so many bytes at an address are in the part of a buffer that is in use.
    pub fn is_in_use(&self, buffer: Word, start: usize, bytes: usize) -> bool {
        let (from, to) = views::used_bytes(at(buffer));
        from <= start && start + bytes <= to
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::heap;

    #[test]
    fn numbers_come_back() {
        let (_lock, mut heap) = heap();
        for i in [0, -1, 1 << 28, -(1 << 28) - 1, i64::MAX, i64::MIN] {
            let word = heap.int(i);
            assert_eq!(heap.as_int(word), Some(i));
            assert_eq!(heap.as_float(word), None);
            assert!(!heap.keeps_cell(word));
        }
        let word = heap.float(-0.5);
        assert_eq!(heap.as_float(word), Some(-0.5));
        assert_eq!(heap.as_number(word), Some(-0.5));
        assert!(heap.keeps_cell(word));
    }

    #[test]
    fn equal_texts_share_an_object() {
        let (_lock, mut heap) = heap();
        let syms = Syms::new();
        let text = |i: u8| [&[b'a'; 90][..], &[i], &[b'z'; 40]].concat();
        let first = heap.string(&text(0), 0);
        let used = heap.used();
        assert_eq!(heap.string(&text(0), 0), first);
        assert_eq!(heap.join_texts(&syms, &[first], 0), first);
        assert_eq!(heap.slice(&syms, first, 0..131, 0), first);
        assert_eq!(heap.used(), used);
        for (other, context) in [(text(1), 0), (text(0), 1), (text(0)[..130].to_vec(), 0)] {
            let word = heap.string(&other, context);
            assert_ne!(word, first);
            assert_eq!(heap.str(&syms, word), Some((&other[..], context)));
        }
        assert_ne!(heap.string_from_set(&text(0), 0), first);
        assert_eq!(heap.str(&syms, first), Some((&text(0)[..], 0)));
    }

    #[test]
    fn texts_keep_bytes_and_context() {
        let (_lock, mut heap) = heap();
        let mut syms = Syms::new();
        let symbol = sym_word(syms.intern(b"symbol"));
        assert_eq!(heap.str(&syms, symbol), Some((&b"symbol"[..], 0)));
        for size in 0..20 {
            let bytes: Vec<u8> = (0..size).collect();
            let word = heap.string(&bytes, 7);
            assert_eq!(heap.str(&syms, word), Some((&bytes[..], 7)));
            let path = heap.path(&bytes);
            assert_eq!(heap.as_path(path), Some(&bytes[..]));
            assert_eq!(heap.str(&syms, path), None);
        }
        let marked = heap.string_from_set(b"x", 0);
        assert!(heap.is_from_set(marked) && !heap.is_from_set(symbol));
    }

    #[test]
    fn equal_long_texts_are_one_object() {
        let (_lock, mut heap) = heap();
        const SIZE: usize = 256;
        let text: Vec<u8> = (0..SIZE).map(|i| i as u8).collect();
        let first = heap.string(&text, 7);
        let end = heap.hp;
        assert_eq!(heap.string_with(SIZE, 7, |room| room.copy_from_slice(&text)), first);
        assert_eq!(heap.hp, end);
        assert_ne!(heap.string(&text, 8), first);
        assert_ne!(heap.string_from_set(&text, 7), first);
        // Each change is seen, also in a byte that the hash does not read.
        for at in [0, 9, 200, SIZE - 1] {
            let mut other = text.clone();
            other[at] ^= 1;
            let word = heap.string(&other, 7);
            assert_ne!(word, first);
            assert_eq!(heap.text_of_object(word), other);
        }
    }

    #[test]
    fn lists_of_all_sizes() {
        let (_lock, mut heap) = heap();
        assert_eq!(heap.list(&[]), EMPTY_LIST);
        let long = FIRST_SPECIAL as usize;
        for n in [1, 2, 3, long - 1, long, long + 1] {
            if cfg!(miri) && n > 3 {
                break;
            }
            let list = heap.list_with(n, |items| {
                for (i, item) in items.iter_mut().enumerate() {
                    *item = i as u32;
                }
            });
            let items = heap.items(list).unwrap();
            assert_eq!((items.len(), items[n - 1]), (n, n as u32 - 1));
        }
        assert_eq!(heap.items(EMPTY_SET), None);
    }

    #[test]
    fn functions_and_thunks() {
        let (_lock, mut heap) = heap();
        let lambda = heap.new_lambda::<false>(header(Kind::Lambda, 77), 5);
        assert_eq!(heap.lambda(lambda), Some((77, 5)));
        let partial = heap.partial(lambda, &[1, 2, 3]);
        assert_eq!(heap.as_partial(partial), Some((lambda, &[1, 2, 3][..])));
        assert!(heap.is_function(partial) && heap.is_function(FIRST_BUILTIN) && !heap.is_function(NULL));
        let thunk = heap.new_thunk(3 << 2 | state::CODE, 4);
        assert!(is_thunk(thunk) && heap.done(thunk).is_none());
        assert_eq!(heap.done(TRUE), Some(TRUE));
    }
}
