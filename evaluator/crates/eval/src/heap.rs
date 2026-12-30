//! Objects and thunks in one region at a fixed address. Only `collect.rs` frees and moves something.
//!
//! No slot of a frame and no word on the operand stack may look like the word of an object or a thunk that does not exist, not
//! even one that nothing has filled yet: `collect.rs` reads all of them. So the memory after both ends is clean: it only has words
//! that `copy_words` wrote too much, from the operand stack or from thunks, and all other numbers there are too small for a word.
//! See `copy_arguments`, too.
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

use crate::ahead::{self, Piece};
use crate::by_word::ByWord;
use crate::par::{self, Team};
use crate::sym::Syms;
use crate::sys::{self, LARGE_WORDS, OBJECT_START, Part, Region};
use crate::team::Caches;
use crate::word::*;

pub(crate) mod views;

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
    /// Then the number of the error. It looks like a busy thunk with body 0, which is the body of nothing.
    pub const FAILED: u32 = BUSY;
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
pub(crate) const STRING_BYTES: usize = 3;
/// In the header of a string: `+` made it from a set, so a path on the right side is not copied to the store.
const FROM_SET: u32 = 1;

#[inline(always)]
pub(crate) fn at(w: Word) -> *mut u32 {
    sys::pointer(BASE.wrapping_add((w as usize).wrapping_mul(8))) as *mut u32
}

/// The word of an object, a thunk or a frame.
#[inline(always)]
pub(crate) fn word_of(p: *mut u32) -> Word {
    // Not `(address - BASE) >> 3`: LLVM makes a constant of 64 bits from `BASE` then.
    ((p.addr() >> 3) as u32).wrapping_sub((BASE >> 3) as u32)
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
    unsafe { (*p, *p.add(1)) }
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

/// `copy_words` writes at least so many words.
const LANE: usize = 8;

/// Copies `count` words, and at most `LANE - 1` words more. So the words after them must be free: in an object that is new, or on the
/// operand stack. Another thread can write the words more in `from`, but nobody uses what they become in `to`.
#[inline(always)]
pub(crate) unsafe fn copy_words(from: *const Word, to: *mut Word, count: usize) {
    type Lane = std::mem::MaybeUninit<[Word; LANE]>;
    // Most copies are short. As a simple loop, this would become a call of the general copy.
    unsafe {
        if cfg!(feature = "sanitize") {
            return std::ptr::copy_nonoverlapping(from, to, count);
        }
        (to as *mut Lane).write_unaligned((from as *const Lane).read_unaligned());
        if count > LANE {
            std::ptr::copy_nonoverlapping(from.add(LANE), to.add(LANE), count - LANE);
        }
    }
}

/// Copies the last word first. For one to four words, a call of the general copy costs more.
#[inline(always)]
pub(crate) unsafe fn copy_few_up(from: *const Word, to: *mut Word, mut count: u32) {
    while count != 0 {
        // LLVM would see a copy here, and call the general one.
        count = sys::opaque(count).wrapping_sub(1);
        unsafe { *to.add(count as usize) = *from.add(count as usize) };
    }
}

/// Copies the arguments of an application, at least one. The state of the next thunk can have the number of a thread, and then it
/// looks like a word. So with several threads, only the last unit of this thunk can give one word more.
#[inline(always)]
pub(crate) unsafe fn copy_arguments<const MANY: bool>(from: *const Word, to: *mut Word, count: usize) {
    unsafe {
        if !MANY {
            return copy_words(from, to, count);
        }
        *(to as *mut u64) = *(from as *const u64);
        if count > 2 {
            std::ptr::copy_nonoverlapping(from.add(2), to.add(2), count - 2);
        }
    }
}

/// Makes the memory from here on clean again. It can clear one unit after the end, too.
#[inline(always)]
pub(crate) unsafe fn clear_words(from: *mut u32, end: *mut u32) {
    let mut lane = from as *mut [u64; 2];
    while (lane as *mut u32) < end {
        unsafe {
            *lane = [0; 2];
            lane = lane.add(1);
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

    /// Forgets everything from `end` on.
    fn cut(&mut self, end: Word) {
        let i = (end - self.first) as usize;
        self.bits.truncate(i / 64 + 1);
        if let Some(last) = self.bits.get_mut(i / 64) {
            *last &= (1 << (i % 64)) - 1;
        }
    }

    fn has(&self, w: Word) -> bool {
        let i = w.wrapping_sub(self.first) as usize;
        self.has_others || self.bits.get(i / 64).is_some_and(|bits| bits >> (i % 64) & 1 != 0)
    }
}

/// How many texts the heap can find again, as a power of two.
const RECENT_BITS: u32 = 16;
const RECENT_TEXTS: usize = 1 << RECENT_BITS;

pub(crate) fn no_texts() -> Vec<Word> {
    vec![0; RECENT_TEXTS]
}

/// The memory for a shorter text is not worth a search.
const LEAST_SHARED: usize = 24;

/// The place for a context and a text with at least 8 bytes, from its length and some of its bytes. A bit of a factor changes no
/// lower bit of the product, so only the highest ones depend on all bytes.
#[inline(always)]
fn sample(bytes: &[u8], context: CtxId) -> usize {
    const PLACES: usize = 4;
    let len = bytes.len();
    let mut state = (context as u64) << 32 | len as u64;
    for i in 0..=PLACES {
        // SAFETY: at least 8 bytes are left there.
        let word = unsafe { (bytes.as_ptr().add((len - 8) * i / PLACES) as *const u64).read_unaligned() };
        state = (state.rotate_left(23) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    (state >> (u64::BITS - RECENT_BITS)) as usize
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
        Space { next, limit: end - MARGIN, end }
    }

    /// The bytes that nobody uses.
    fn rest(&self) -> usize {
        self.end.saturating_sub(self.next)
    }

    /// More room, at least so many bytes, and the new part. If this space `can_grow` and the part comes directly after it, nothing
    /// is lost: then the space only gets longer.
    fn more(&self, kind: Part, bytes: usize, room: usize, can_grow: bool) -> Option<(Space, (usize, usize))> {
        if can_grow && let Some(part) = kind.take_next(self.end, bytes.saturating_sub(self.rest()), room) {
            return Some((Space::new((self.next, part.1)), part));
        }
        kind.take(bytes, room).map(|part| (Space::new(part), part))
    }
}

/// Where the next object and the next thunk go.
#[derive(Clone, Copy)]
pub(crate) struct Ends {
    pub objects: *mut u32,
    pub thunks: *mut u32,
}

/// The words of `Ends`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct EndWords {
    pub objects: Word,
    pub thunks: Word,
}

impl Ends {
    pub fn words(self) -> EndWords {
        EndWords { objects: word_of(self.objects), thunks: word_of(self.thunks) }
    }
}

impl EndWords {
    pub fn least(self, other: EndWords) -> EndWords {
        EndWords { objects: self.objects.min(other.objects), thunks: self.thunks.min(other.thunks) }
    }
}

/// The heap may have only `goal` bytes, but the next ones can be thunks where the ones before the last collection were objects. Then
/// some memory of one area should go back to the system before the other one gets more. This says how much of each area stays, if it
/// is not all. If little is known, or if no area needs more than it had, nothing goes back: the program would get the same memory
/// again, and that costs much time.
fn needed_of_both(goal: usize, used: [usize; 2], touched: [usize; 2], made: [usize; 2]) -> Option<[usize; 2]> {
    const STEP: usize = 16 << 20;
    let made_all = made[0] + made[1];
    if touched[0] + touched[1] <= goal.saturating_add(goal / 32) || made_all < (goal / 6).max(1) {
        return None;
    }
    let room = goal.saturating_sub(used[0] + used[1]) as f64 / made_all as f64;
    let needed = [0, 1].map(|i| (used[i] + (made[i] as f64 * room) as usize).next_multiple_of(STEP));
    let grows = [0, 1].iter().any(|&i| needed[i] >= touched[i] + STEP);
    let needed = [0, 1].map(|i| needed[i].min(touched[i]));
    (grows && needed[0] + needed[1] + 2 * STEP <= touched[0] + touched[1]).then_some(needed)
}

/// The number of words of a text object with so many bytes.
#[inline(always)]
pub(crate) fn text_words(bytes: u32) -> usize {
    STRING_BYTES + (bytes as usize).div_ceil(4)
}

/// Writes an integer or a float to four new words.
pub(crate) unsafe fn fill_wide(object: *mut u32, kind: Kind, bits: u64) {
    unsafe {
        write_pair(object, header(kind, 0), 0);
        (object.add(2) as *mut u64).write(bits);
    }
}

/// Writes a text object without its bytes, and returns the room for them.
#[inline(always)]
pub(crate) unsafe fn fill_text<'t>(object: *mut u32, header: u32, len: usize, context: CtxId) -> &'t mut [u8] {
    unsafe {
        write_pair(object, header, context);
        *object.add(2) = len as u32;
        std::slice::from_raw_parts_mut(object.add(STRING_BYTES) as *mut u8, len)
    }
}

/// See `Heap::is_small`. With 128 MiB, a large evaluation needs a fifth more memory.
const SMALL: usize = 64 << 20;

pub struct Heap {
    pub(crate) ends: Ends,
    /// `Space::limit` and `Space::end` of both areas. With one thread, `object_limit` is where `collect.rs` looks at the heap.
    object_limit: usize,
    /// The same for native code between two evaluations, which can free more.
    outer_limit: usize,
    object_end: usize,
    /// See `Heap::is_small`.
    small_end: usize,
    /// The last `new_border` or `ends_at_start`.
    border: Ends,
    thunk_limit: usize,
    thunk_end: usize,
    /// This thread has only a part of the area, and others have more of them.
    is_shared: bool,
    /// Another thread can have made a part of the heap. It stays true.
    pub has_had_helper: bool,
    /// The main thread looks at the parts that others take, too.
    watches: bool,
    /// The parts of the objects at the last `look_after`.
    seen_parts: usize,
    /// `None` in a helper thread.
    region: Option<Region>,
    /// `None` in the main thread.
    team: Option<Team>,
    /// The bits that are 0 in the state of a thunk whose value this thread can use at once. See `height.rs`.
    unsettled: u32,
    /// The bytes for objects and for thunks.
    rooms: (usize, usize),
    /// The bytes of the parts that a helper took for the current cell of its task, and for those before.
    cell_bytes: usize,
    earlier_bytes: usize,
    /// See `Task::root`.
    pub(crate) root: u32,
    /// What this helper filled, where the last pieces of objects and of thunks start, and how many belong to earlier cells, with how
    /// many bytes.
    pieces: Vec<Piece>,
    piece: EndWords,
    earlier_pieces: usize,
    bytes_of_pieces: usize,
    /// The bytes of the area for objects and of the one for thunks that have their memory, at the last collection.
    touched: [usize; 2],
    /// The frame of a file: no slots, no outer frame.
    pub root_frame: Word,
    pub counts: Counts,
    pub(crate) by_word: ByWord,
    objects: Starts,
    thunks: Starts,
}

/// Something with fewer words fits between `Space::limit` and `Space::end`.
const SMALL_WORDS: usize = 1 << 18;
const MARGIN: usize = 4 * SMALL_WORDS;
pub(crate) const FIRST_OBJECT: Word = (OBJECT_START / 8) as Word;
/// These thunks do not exist, because the state of an application that runs looks like the word of one of them.
pub(crate) const NO_THUNKS: u32 = 1 << 10;

impl Heap {
    pub fn new() -> std::io::Result<Heap> {
        let region = Region::new()?;
        ahead::start();
        let mut heap = Heap::empty(region.rooms());
        heap.region = Some(region);
        if !par::is_on() {
            heap.take_all();
            heap.ends.thunks = at(FIRST_THUNK + NO_THUNKS);
        }
        let root = heap.alloc(2);
        unsafe { write_pair(root, header(Kind::Frame, 0), 0) };
        heap.root_frame = word_of(root);
        Ok(heap)
    }

    /// The heap of a helper thread. Its first part comes from the thread that wakes it.
    pub fn again(&self, team: Team) -> Heap {
        const HEIGHT: u32 = !(2 * state::EARLY - 1);
        Heap {
            root_frame: self.root_frame,
            team: Some(team),
            by_word: ByWord::default(),
            unsettled: 3 | HEIGHT,
            ..Heap::empty(self.rooms)
        }
    }

    fn empty(rooms: (usize, usize)) -> Heap {
        Heap {
            ends: Ends { objects: at(FIRST_OBJECT), thunks: at(FIRST_THUNK) },
            object_limit: 0,
            outer_limit: usize::MAX,
            object_end: 0,
            small_end: at(FIRST_OBJECT).addr() + SMALL,
            border: Ends { objects: std::ptr::null_mut(), thunks: std::ptr::null_mut() },
            thunk_limit: 0,
            thunk_end: 0,
            is_shared: par::is_on(),
            has_had_helper: false,
            watches: false,
            seen_parts: 0,
            region: None,
            team: None,
            unsettled: 3 | state::EARLY,
            rooms,
            cell_bytes: 0,
            earlier_bytes: 0,
            root: 0,
            pieces: Vec::new(),
            piece: EndWords::default(),
            earlier_pieces: 0,
            bytes_of_pieces: 0,
            touched: [0; 2],
            root_frame: 0,
            counts: Counts::default(),
            by_word: ByWord::new(),
            objects: Starts::new(FIRST_OBJECT),
            thunks: Starts::new(FIRST_THUNK),
        }
    }

    /// The heap has no values after this. The code and its constants stay.
    pub fn forget_values(&self) {
        self.region.as_ref().expect("the heap of the main thread").forget_values();
    }

    /// The stacks of the main thread.
    pub fn stacks(&self) -> sys::Stacks {
        self.region.as_ref().expect("the heap of the main thread").stacks()
    }

    /// This thread goes on alone, with all the room that is left. `areas` are those of all other threads.
    pub(crate) fn join(&mut self, areas: Vec<Area>) {
        let own = self.take_area();
        areas.iter().chain([&own]).for_each(|area| Heap::close(area.objects));
        (self.is_shared, self.watches) = (false, false);
        self.take_all();
    }

    /// After `join`, for a thread that goes on without `share`.
    pub(crate) fn clean_rest(&mut self) {
        // SAFETY: the heap ends before it.
        unsafe {
            Part::Objects.clean((self.ends.objects.addr(), self.object_end));
            Part::Thunks.clean((self.ends.thunks.addr(), self.thunk_end));
        }
    }

    /// The bytes for objects and for thunks.
    pub(crate) fn rooms(&self) -> (usize, usize) {
        self.rooms
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.is_shared
    }

    /// The other way: this thread has only the last part now.
    pub(crate) fn share(&mut self) {
        let space = |part: Part, end: *mut u32| {
            let place = (end.addr(), part.free_after(end.addr() - part.first()));
            // SAFETY: the heap ends before it.
            unsafe { part.clean(place) };
            Space::new(place)
        };
        let (objects, thunks) = (space(Part::Objects, self.ends.objects), space(Part::Thunks, self.ends.thunks));
        self.set_objects(objects);
        self.set_thunks(thunks);
        (self.is_shared, self.watches) = (true, true);
    }

    /// The rest of a part that nobody uses becomes one dead text, because `collect.rs` goes from one object to the next. For
    /// thunks, clean memory is good enough.
    fn close(rest: Space) {
        let words = rest.rest() / 4;
        let object = sys::pointer(rest.next) as *mut u32;
        // SAFETY: the memory of a part, after its last object. Each object has a multiple of 8 bytes.
        unsafe {
            match words {
                0 => {}
                2 => write_pair(object, header(Kind::List, 1), EMPTY_LIST),
                _ => {
                    write_pair(object, header(Kind::Str, 0), 0);
                    *object.add(2) = ((words - STRING_BYTES) * 4) as u32;
                }
            }
        }
    }

    fn take_all(&mut self) {
        let all = |part: Part, room: usize| part.take_rest(room).unwrap_or_else(|| sys::exit_full("heap"));
        self.set_objects(Space::new(all(Part::Objects, self.rooms.0)));
        self.set_thunks(Space::new(all(Part::Thunks, self.rooms.1)));
    }

    /// Gives the parts away. After this, the thread can make nothing before `set_area`.
    pub(crate) fn take_area(&mut self) -> Area {
        self.end_piece();
        let area = Area {
            objects: Space { next: self.ends.objects.addr(), limit: self.own_object_limit(), end: self.object_end },
            thunks: Space { next: self.ends.thunks.addr(), limit: self.thunk_limit, end: self.thunk_end },
            caches: Caches::default(),
        };
        (self.object_limit, self.object_end, self.thunk_limit, self.thunk_end) = (0, 0, 0, 0);
        area
    }

    pub(crate) fn set_area(&mut self, area: Area) {
        self.set_objects(area.objects);
        self.set_thunks(area.thunks);
        self.piece = self.own_ends();
    }

    /// Before this helper goes on at another place.
    fn end_piece(&mut self) {
        if self.team.is_some() {
            let (start, end) = (self.piece, self.own_ends());
            self.piece = end;
            let pieces = [(start.objects, end.objects), (start.thunks, end.thunks)];
            self.pieces.extend(pieces.into_iter().filter(|&(start, end)| start < end));
        }
    }

    /// After a cell of a task. The pieces of small ones stay for the next one. The number is what a cell without a value has filled.
    pub(crate) fn end_pieces(&mut self, has_value: bool, has_parts: bool) -> (usize, Option<Vec<Piece>>) {
        self.end_piece();
        if !has_value {
            let lost = ahead::bytes_of(&self.pieces[self.earlier_pieces..]);
            self.pieces.truncate(self.earlier_pieces);
            return (lost, None);
        }
        self.join_pieces();
        if !has_parts && self.bytes_of_pieces < ahead::SMALL_ROOT {
            return (0, None);
        }
        (self.earlier_pieces, self.bytes_of_pieces) = (0, 0);
        (0, Some(std::mem::take(&mut self.pieces)))
    }

    /// The last cell has a value, so its pieces belong to the earlier ones. Mostly each of them starts at the end of one of these.
    fn join_pieces(&mut self) {
        let mut count = self.earlier_pieces;
        for i in self.earlier_pieces..self.pieces.len() {
            let (start, end) = self.pieces[i];
            self.bytes_of_pieces += (end - start) as usize * 8;
            match self.pieces[count.saturating_sub(2)..count].iter_mut().find(|last| last.1 == start) {
                Some(last) => last.1 = end,
                None => {
                    self.pieces[count] = (start, end);
                    count += 1;
                }
            }
        }
        self.pieces.truncate(count);
        self.earlier_pieces = count;
    }

    /// A collection has moved all.
    pub(crate) fn forget_pieces(&mut self) {
        self.pieces.clear();
        (self.earlier_pieces, self.bytes_of_pieces) = (0, 0);
    }

    /// Without the sign of `note_part`.
    fn own_object_limit(&self) -> usize {
        if self.team.is_none() { self.object_limit } else { self.object_end.saturating_sub(MARGIN) }
    }

    fn set_objects(&mut self, space: Space) {
        self.ends.objects = sys::pointer(space.next) as *mut u32;
        (self.object_limit, self.object_end) = (space.limit, space.end);
        if !self.watches {
            // With several threads, the last look decides, also after the main thread has waited without its parts.
            // A helper is always past it, so that it asks at each safe point if it has to end.
            self.outer_limit = if self.team.is_none() { space.limit } else { 0 };
        }
    }

    fn set_thunks(&mut self, space: Space) {
        self.ends.thunks = sys::pointer(space.next) as *mut u32;
        (self.thunk_limit, self.thunk_end) = (space.limit, space.end);
    }

    /// Whether the parts of this thread are nearly full.
    #[inline(always)]
    pub(crate) fn needs_parts(&self) -> bool {
        self.ends.objects.addr() > self.object_limit || self.ends.thunks.addr() > self.thunk_limit
    }

    /// The bytes of the parts that a helper took for the cell of its task that it evaluates now.
    pub(crate) fn cell_bytes(&self) -> usize {
        self.cell_bytes
    }

    /// For a helper, before the next cell.
    pub(crate) fn start_cell(&mut self) {
        self.earlier_bytes += std::mem::take(&mut self.cell_bytes);
    }

    /// For a helper, before a task.
    pub(crate) fn start_task(&mut self) {
        (self.cell_bytes, self.earlier_bytes) = (0, 0);
    }

    /// The same for the whole cell of the task, with what it needed from `start_task` on.
    pub(crate) fn task_bytes(&self) -> usize {
        self.cell_bytes + self.earlier_bytes
    }

    fn note_part(&mut self, (start, end): (usize, usize)) {
        if self.team.is_none() {
            ahead::note_used(end - start);
        } else {
            self.cell_bytes += end - start;
            ahead::note_made(end - start, self.root);
            // `needs_parts` at the next step, also if the parts always end in the middle of a native operation.
            self.object_limit = 0;
        }
    }

    /// Takes new parts if those of this thread are nearly full. False: there is no part for a helper. The last ones are for the main
    /// thread, and for what a helper makes before its next question.
    #[cold]
    #[inline(never)]
    pub(crate) fn take_parts(&mut self, is_helper: bool) -> bool {
        const KEPT: usize = 16;
        let is_short = |part: Part, room: usize| part.taken() + KEPT * part.step() > room;
        let is_near_end = || is_short(Part::Objects, self.rooms.0) || is_short(Part::Thunks, self.rooms.1);
        if is_helper && (is_near_end() || sys::is_memory_full()) {
            return false;
        }
        self.object_limit = self.own_object_limit();
        if self.ends.objects.addr() > self.object_limit {
            self.more_objects(0);
        }
        if self.ends.thunks.addr() > self.thunk_limit {
            self.more_thunks(0);
        }
        true
    }

    /// A new part with room for so many words.
    #[cold]
    #[inline(never)]
    fn more_objects(&mut self, words: usize) {
        if !par::is_on() && self.object_end != 0 {
            // All room is taken.
            if words * 4 + MARGIN > self.object_end.saturating_sub(self.ends.objects.addr()) {
                sys::exit_full("heap");
            }
            return;
        }
        if (words * 4).max(MARGIN) > self.object_end.saturating_sub(self.ends.objects.addr()) {
            if self.team.is_some() {
                ahead::check_room(words * 4);
            }
            let least = words * 4 + 8 * SMALL_WORDS;
            let old = Space { next: self.ends.objects.addr(), limit: 0, end: self.object_end };
            let is_first = self.team.is_some() && self.object_end == 0;
            let least = least.max(Part::Objects.usual_step(is_first));
            if sys::is_memory_lost() {
                sys::exit_full("heap");
            }
            let more = old.more(Part::Objects, least, self.rooms.0, self.can_grow_from(self.object_end));
            let (space, part) = more.unwrap_or_else(|| sys::exit_full("heap"));
            if space.next != old.next {
                self.end_piece();
                Heap::close(old);
            }
            if is_first {
                sys::start_small(part.0);
            }
            self.set_objects(space);
            self.piece.objects = word_of(self.ends.objects);
            self.note_part(part);
            if self.watches {
                // `is_past_limit` until the next look.
                self.object_limit = 0;
            }
        }
    }

    /// See `new_border`. A helper does not know the border.
    fn can_grow_from(&self, end: usize) -> bool {
        self.team.is_none() && end != self.border.objects.addr() && end != self.border.thunks.addr()
    }

    /// As `more_objects`.
    #[cold]
    #[inline(never)]
    fn more_thunks(&mut self, words: usize) {
        if words * 4 > self.thunk_end.saturating_sub(self.ends.thunks.addr())
            || self.ends.thunks.addr() > self.thunk_limit
        {
            let least = words * 4 + 8 * SMALL_WORDS;
            let old = Space { next: self.ends.thunks.addr(), limit: 0, end: self.thunk_end };
            let is_first = self.team.is_some() && self.thunk_end == 0;
            let least = least.max(Part::Thunks.usual_step(is_first));
            if sys::is_memory_lost() {
                sys::exit_full("heap");
            }
            let more = old.more(Part::Thunks, least, self.rooms.1, self.can_grow_from(self.thunk_end));
            let (space, part) = more.unwrap_or_else(|| sys::exit_full("heap"));
            if is_first {
                sys::start_small(part.0);
            }
            if space.next != old.next {
                self.end_piece();
            }
            self.set_thunks(space);
            self.piece.thunks = word_of(self.ends.thunks);
            self.note_part(part);
        }
    }

    /// Whether it is time to look at the heap.
    #[inline(always)]
    pub(crate) fn is_past_limit(&self) -> bool {
        self.ends.objects.addr() > self.object_limit
    }

    /// The same for native code between two evaluations.
    #[inline(always)]
    pub fn is_past_outer_limit(&self) -> bool {
        self.ends.objects.addr() > self.outer_limit || self.has_new_part()
    }

    /// Whether so little lies before a new object that native code need not tell what it has. All of this counts as live then, and most
    /// small programs never have more. After the first collection, the answer is always no: the parts of the helpers can lie above
    /// that of the main thread then.
    #[inline(always)]
    pub(crate) fn is_small(&self) -> bool {
        self.ends.objects.addr() < self.small_end
    }

    /// From now on, native code always tells what it has.
    pub(crate) fn note_large(&mut self) {
        self.small_end = 0;
    }

    /// Whether any thread has a new part since the last look. Only for the main thread.
    #[inline(always)]
    pub(crate) fn has_new_part(&self) -> bool {
        self.watches && Part::Objects.taken() != self.seen_parts
    }

    /// No thread looks at the heap again.
    pub(crate) fn stop_looking(&mut self) {
        self.watches = false;
        (self.object_limit, self.outer_limit) = (self.object_end.saturating_sub(MARGIN), usize::MAX);
    }

    pub(crate) fn look_at_huge_pages(&mut self) {
        let bytes = self.bytes();
        if let Some(region) = &mut self.region {
            region.look_at_huge_pages(bytes);
        }
    }

    /// The next look comes after so many bytes of new objects. Native code between two evaluations looks at once, if it is
    /// `outside_now`. With several threads, it comes when any thread takes a new part.
    pub(crate) fn look_after(&mut self, bytes: usize, outside_now: bool) {
        if self.is_shared {
            (self.watches, self.seen_parts) = (true, Part::Objects.taken());
            self.object_limit = self.object_end.saturating_sub(MARGIN);
            self.outer_limit = if outside_now { 0 } else { usize::MAX };
            return;
        }
        self.object_limit = self.ends.objects.addr().saturating_add(bytes).min(self.object_end - MARGIN);
        self.outer_limit = if outside_now { 0 } else { self.object_limit };
    }

    /// The bytes of the parts of this thread that have nothing in them yet.
    pub(crate) fn rest(&self) -> usize {
        self.object_end.saturating_sub(self.ends.objects.addr())
            + self.thunk_end.saturating_sub(self.ends.thunks.addr())
    }

    /// Everything that exists lies before these words.
    pub(crate) fn end_words(&self) -> EndWords {
        if self.is_shared {
            let end = |part: Part| word_of(sys::pointer(part.first() + part.taken()) as *mut u32);
            return EndWords { objects: end(Part::Objects), thunks: end(Part::Thunks) };
        }
        self.own_ends()
    }

    /// Where this thread makes its next object and its next thunk.
    pub(crate) fn own_ends(&self) -> EndWords {
        EndWords { objects: word_of(self.ends.objects), thunks: word_of(self.ends.thunks) }
    }

    /// The same, and no later object or thunk starts before these words and ends after them. `collect.rs` starts to read there.
    pub(crate) fn new_border(&mut self) -> EndWords {
        let ends = self.end_words();
        self.border = Ends { objects: at(ends.objects), thunks: at(ends.thunks) };
        ends
    }

    /// Everything that exists now lies before these addresses. Native code that calls `run` has nothing else. As long as there is one
    /// thread, everything new comes after them, too. Later, only what other threads make does so for sure.
    #[inline(always)]
    pub(crate) fn ends_at_start<const MANY: bool>(&mut self) -> Ends {
        if !MANY || !self.has_had_helper {
            return self.ends;
        }
        let end = |part: Part| sys::pointer(part.first() + part.taken()) as *mut u32;
        self.border = Ends { objects: end(Part::Objects), thunks: end(Part::Thunks) };
        self.border
    }

    /// After a collection: the new ends. Nobody can reach the memory after them, so it becomes zero, or it gets `poison` in each
    /// word. It stays in the process, because new memory from the system would cost more: see `give_back`. With several threads, the
    /// one that takes a part cleans it: see `Part::note_old`. The words after the old ends that `copy_words` wrote too much can be
    /// dead now.
    pub(crate) unsafe fn shrink(&mut self, to: EndWords, poison: Option<u32>) {
        self.touched = self.touched_now();
        let old = std::mem::replace(&mut self.ends, Ends { objects: at(to.objects), thunks: at(to.thunks) });
        let parts = [
            (Part::Objects, self.ends.objects, old.objects, self.object_end),
            (Part::Thunks, self.ends.thunks, old.thunks, self.thunk_end),
        ];
        for (part, from, to, end) in parts {
            let to = to.with_addr((to.addr() + LANE * 4).min(end));
            match poison {
                Some(word) => unsafe { std::slice::from_raw_parts_mut(from, to.offset_from_unsigned(from)) }.fill(word),
                None if par::is_on() => part.note_old(to.addr()),
                None => unsafe { sys::zero(from.addr(), to.addr()) },
            }
        }
    }

    /// The bytes of both areas that have been in use, because freed memory stays.
    fn touched_now(&self) -> [usize; 2] {
        let ends = self.end_words();
        let now = [ends.objects - FIRST_OBJECT, ends.thunks - FIRST_THUNK].map(|units| units as usize * 8);
        [now[0].max(self.touched[0]), now[1].max(self.touched[1])]
    }

    pub(crate) fn resident(&self) -> usize {
        self.touched_now().iter().sum()
    }

    /// See `needed_of_both`. `made` is what came to each area after the last collection.
    pub(crate) fn needed(&self, goal: usize, made: [usize; 2]) -> Option<[usize; 2]> {
        let ends = self.end_words();
        let used = [ends.objects - FIRST_OBJECT, ends.thunks - FIRST_THUNK].map(|units| units as usize * 8);
        needed_of_both(goal, used, self.touched_now(), made)
    }

    /// The memory after the end of the heap goes back to the system. No other thread runs.
    pub(crate) fn give_rest_back(&mut self) {
        let ends = self.end_words();
        self.give_back([ends.objects - FIRST_OBJECT, ends.thunks - FIRST_THUNK].map(|units| units as usize * 8));
    }

    /// Only these bytes of each area stay in the process. No other thread runs.
    pub(crate) fn give_back(&mut self, needed: [usize; 2]) {
        debug_assert!(!self.is_shared);
        let touched = self.touched_now();
        for (i, part) in [Part::Objects, Part::Thunks].into_iter().enumerate() {
            // SAFETY: the heap ends before it.
            unsafe { sys::clean(part.first() + needed[i], part.first() + touched[i]) };
        }
        self.touched = needed;
    }

    /// For a debug build, after a collection: the words of all objects and of all thunks from the fence on.
    pub(crate) fn note_starts(&mut self, fence: EndWords, [objects, thunks]: [Vec<Word>; 2]) {
        self.objects.cut(fence.objects);
        self.thunks.cut(fence.thunks);
        objects.into_iter().for_each(|w| self.objects.add(w));
        thunks.into_iter().for_each(|w| self.thunks.add(w));
    }

    /// Bytes of objects and of thunks. With several threads, these are the bytes of all parts that a thread took.
    pub fn used(&self) -> (usize, usize) {
        let rest = (
            self.object_end.saturating_sub(self.ends.objects.addr()),
            self.thunk_end.saturating_sub(self.ends.thunks.addr()),
        );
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
        if words >= SMALL_WORDS || self.ends.objects.addr() > self.object_limit {
            std::hint::cold_path();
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
        let object = self.ends.objects;
        self.ends.objects = unsafe { object.add((words + 1) & !1) };
        if cfg!(debug_assertions) {
            self.objects.add(word_of(object));
        }
        object
    }

    /// Writes something to two words that an object does not need any more, because `collect.rs` goes from one object to the next.
    pub(crate) unsafe fn fill_unit(&mut self, words: *mut u32) {
        unsafe { write_pair(words, header(Kind::List, 1), EMPTY_LIST) };
        if cfg!(debug_assertions) {
            self.objects.add(word_of(words));
        }
    }

    /// Room for a thunk with so many words. The next `alloc_thunk` or `new_thunk` takes it.
    #[inline(always)]
    pub(crate) fn thunk_room(&mut self, words: usize) {
        if words >= SMALL_WORDS || self.ends.thunks.addr() > self.thunk_limit {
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
        let thunk = self.ends.thunks;
        unsafe {
            self.ends.thunks = thunk.add(2);
            write_pair(thunk, state, frame);
        }
        self.thunk_word(thunk)
    }

    /// A thunk that applies `f` to `args`.
    #[inline]
    pub fn app(&mut self, f: Word, args: &[Word]) -> Word {
        crate::count!(self.counts.applications);
        self.thunk_room(2 + args.len());
        let thunk = self.ends.thunks;
        unsafe {
            self.ends.thunks = thunk.add((2 + args.len() + 1) & !1);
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

    /// The function and the argument of a call with one argument that has no value yet.
    pub(crate) fn waiting_call(&self, cell: Word) -> Option<(Word, Word)> {
        let (state, function) = unsafe { read_shared::<true>(at(cell)) };
        let state = if par::is_busy(state) { par::unclaimed(state) } else { state };
        if state & 3 != state::APPLY || par::argument_count(state) != 1 {
            return None;
        }
        Some((function, unsafe { *at(cell).add(2) }))
    }

    #[inline(always)]
    fn thunk_word(&mut self, thunk: *mut u32) -> Word {
        if cfg!(debug_assertions) {
            debug_assert!(self.ends.thunks.addr() <= self.thunk_end);
            self.thunks.add(word_of(thunk));
        }
        word_of(thunk)
    }

    /// The address of an object. In a debug build, this fails if no object starts there.
    #[inline(always)]
    pub(crate) fn object(&self, w: Word) -> *mut u32 {
        debug_assert!(is_obj(w) && (w < FIRST_OBJECT || self.objects.has(w)), "no object starts at the word {w:#x}");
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

    /// Whether nobody has to evaluate this thunk any more. It can be too early for its value: see `state::EARLY`.
    pub(crate) fn has_value(&self, thunk: Word) -> bool {
        // SAFETY: the address of a thunk.
        unsafe { par::read(at(thunk)) & 3 == state::DONE }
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

    /// A number for the code of a thunk that nobody has forced.
    pub(crate) fn code_of(&self, cell: Word) -> Option<u32> {
        // SAFETY: the address of a thunk.
        let (state, second) = is_thunk(cell).then(|| unsafe { read_shared::<true>(at(cell)) })?;
        match state & 3 {
            state::CODE => Some(state >> 2),
            state::APPLY => self.code_of_function(second),
            _ => None,
        }
    }

    pub(crate) fn code_of_function(&self, function: Word) -> Option<u32> {
        let mut function = self.done(function)?;
        while let Some((inner, _)) = self.as_partial(function) {
            function = inner;
        }
        match self.lambda(function) {
            Some((body, _)) => Some(body),
            None if is_builtin(function) => Some(!function),
            None => None,
        }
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
        unsafe { fill_wide(object, kind, bits) };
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
            sys::exit_full("string");
        }
        let object = self.alloc(text_words(len as u32));
        (word_of(object), unsafe { fill_text(object, header(kind, x), len, context) })
    }

    /// The string with this text, or an older one. On a NixOS system, half of the memory for texts would hold a text again.
    #[inline(always)]
    pub fn string(&mut self, bytes: &[u8], context: CtxId) -> Word {
        if bytes.len() < LEAST_SHARED { self.new_string(bytes, context) } else { self.shared_string(bytes, context) }
    }

    fn new_string(&mut self, bytes: &[u8], context: CtxId) -> Word {
        let (word, room) = self.text_object(Kind::Str, 0, bytes.len(), context);
        // SAFETY: it has room for the text.
        unsafe { crate::lanes_text::copy_text(bytes, room.as_mut_ptr()) };
        word
    }

    #[inline(never)]
    fn shared_string(&mut self, bytes: &[u8], context: CtxId) -> Word {
        let place = sample(bytes, context);
        if let Some(known) = self.known_text(place, bytes, context) {
            return known;
        }
        let text = self.new_string(bytes, context);
        self.by_word.texts[place] = text;
        text
    }

    #[inline(always)]
    fn known_text(&self, place: usize, bytes: &[u8], context: CtxId) -> Option<Word> {
        let known = self.by_word.texts[place];
        let is_same = known != 0 && unsafe { *at(known).add(1) == context && *self.text_at(known) == *bytes };
        is_same.then_some(known)
    }

    /// As `string`. `fill` writes all bytes.
    pub fn string_with(&mut self, len: usize, context: CtxId, fill: impl FnOnce(&mut [u8])) -> Word {
        let (text, room) = self.text_object(Kind::Str, 0, len, context);
        fill(room);
        self.shared(text)
    }

    /// The last object made, or an older one with the same text.
    #[inline(never)]
    fn shared(&mut self, text: Word) -> Word {
        let bytes = unsafe { self.text_at(text) };
        if bytes.len() < LEAST_SHARED {
            return text;
        }
        let context = unsafe { *at(text).add(1) };
        let place = sample(bytes, context);
        if let Some(known) = self.known_text(place, bytes, context) {
            unsafe { clear_words(at(text), self.ends.objects) };
            self.ends.objects = at(text);
            return known;
        }
        self.by_word.texts[place] = text;
        text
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
            let place = std::ptr::from_ref(&self.items(list).expect("a list")[i]).addr();
            // SAFETY: `item` found an item at this place, and nobody holds a reference to the items here. A list that shares the
            // items has the same thunk there.
            unsafe { *sys::pointer(place).cast::<Word>() = value };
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
            sys::exit_full("list");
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
        self.done_state(w) != state::DONE
    }

    /// The state of a thunk with this value: `DONE_CELL` if `keeps_cell`, else `DONE`.
    #[inline(always)]
    pub fn done_state(&self, w: Word) -> u32 {
        if is_obj(w) {
            const PLAIN: u32 = 1 << Kind::Str as u32 | 1 << Kind::Path as u32 | 1 << Kind::Big as u32;
            const KEPT: u32 = !PLAIN << state::DONE_CELL.trailing_zeros();
            return KEPT.wrapping_shr(unsafe { kind_at(self.object(w)) }) & state::DONE_CELL;
        }
        if is_builtin(w) { state::DONE_CELL } else { state::DONE }
    }
}

/// Whether a word is the one of an object that lies outside of the heap, see `Code::objects`.
pub(crate) fn is_constant(w: Word) -> bool {
    w != 0 && w < FIRST_OBJECT
}

/// For `testing::check_heap` and `collect::check`, in a debug build.
#[cfg(any(test, debug_assertions))]
impl Heap {
    /// All objects with their words, in the order of their addresses.
    pub fn all_objects(&self) -> Vec<(Word, &[u32])> {
        self.all(&self.objects, self.ends.objects)
    }

    pub fn all_thunks(&self) -> Vec<(Word, &[u32])> {
        self.all(&self.thunks, self.ends.thunks)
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
    fn memory_goes_back_only_if_the_other_area_needs_it() {
        let needed = |used: [usize; 2], touched: [usize; 2], made: [usize; 2]| {
            let mib = |all: [usize; 2]| all.map(|n| n << 20);
            needed_of_both(448 << 20, mib(used), mib(touched), mib(made)).map(|all| all.map(|n| n >> 20))
        };
        // Directly after a collection, nobody knows what comes.
        assert_eq!(needed([4, 2], [420, 300], [0, 0]), None);
        assert_eq!(needed([20, 2], [420, 300], [16, 0]), None);
        // The same mix as before.
        assert_eq!(needed([64, 36], [420, 300], [60, 34]), None);
        // Now there are more thunks.
        assert_eq!(needed([34, 74], [118, 418], [33, 73]), Some([118, 320]));
        assert_eq!(needed([48, 48], [114, 424], [47, 47]), Some([114, 224]));
        // There is room for all.
        assert_eq!(needed([34, 74], [118, 300], [33, 73]), None);
    }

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
    fn each_rest_of_a_part_is_an_object() {
        for words in [2, 4, 6, 16] {
            let mut memory = [u64::MAX; 8];
            let next = memory.as_mut_ptr().expose_provenance();
            Heap::close(Space { next, limit: 0, end: next + words * 4 });
            let object = memory.as_mut_ptr().cast::<u32>();
            // SAFETY: the memory has an object now.
            let size = unsafe {
                match read_pair(object) {
                    (head, second) if head as u8 == Kind::List as u8 => views::size_of_list(head >> 8, second),
                    _ => views::size_of_text(object),
                }
            };
            assert_eq!(size.next_multiple_of(2), words);
        }
    }

    #[test]
    fn a_collection_cleans_what_was_copied_after_the_end() {
        let (_lock, mut heap) = heap();
        let ends = heap.end_words();
        for poison in [None, Some(0xC0C0_C0C0)] {
            let words =
                [header(Kind::List, 1), FIRST_THUNK + 5, FIRST_THUNK + 6, FIRST_THUNK + 7, 0, 0, 0, FIRST_THUNK + 8];
            let copy = heap.alloc(2);
            unsafe {
                copy_words(words.as_ptr(), copy, 2);
                heap.shrink(ends, poison);
                let left: Vec<u32> = (0..LANE).map(|i| *copy.add(i)).collect();
                assert_eq!(left, [poison.unwrap_or(0); LANE]);
            }
        }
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
        let end = heap.ends.objects;
        assert_eq!(heap.string_with(SIZE, 7, |room| room.copy_from_slice(&text)), first);
        assert_eq!(heap.ends.objects, end);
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

    #[test]
    fn the_pieces_of_many_small_cells_are_few() {
        let (_lock, mut heap) = heap();
        let most = (ahead::SMALL_ROOT / 8) as Word;
        let mut end_cell = |new: &[Piece], has_value: bool| {
            heap.pieces.extend_from_slice(new);
            let (lost, ended) = heap.end_pieces(has_value, false);
            assert_eq!(lost, if has_value { 0 } else { ahead::bytes_of(new) });
            (heap.pieces.clone(), ended)
        };
        for i in 0..100 {
            end_cell(&[(100 + i, 101 + i), (1 << 20 | i * 2, 1 << 20 | (i * 2 + 2))], true);
        }
        let first = [(100, 200), (1 << 20, 1 << 20 | 200)];
        assert_eq!(end_cell(&[], true).0, first);
        assert_eq!(end_cell(&[(200, 300)], false).0, first, "a cell without a value");
        let (kept, ended) = end_cell(&[(300, most)], true);
        assert_eq!((kept, ended), (vec![], Some(vec![first[0], first[1], (300, most)])));
        assert_eq!(end_cell(&[(most, most + 5)], true).0, [(most, most + 5)], "the sum starts again");
    }
}
