//! Finds what can be reached in the new part of the heap.
//!
//! A closure keeps only the slots that its code can read. A cell whose thunk is done becomes the value, if nobody can see the
//! difference.
//!
//! With `MANY`, several threads do this. The one that gives something its mark looks at it, and nobody else writes to it.
//! Two threads can write the value of a thunk to the same place, but this is the same word.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use super::area::Area;
use super::cut::{Cuts, Moves, Part};
use super::goal::Weight;
use super::old::Piece;
use super::roots::Roots;
use super::team::{Crew, Pool};
use super::uses::{Uses, locked};
use crate::alias::Aliases;
use crate::code::Code;
use crate::effects::Table;
use crate::heap::views::{View, items_in_buffer, items_in_list, size_of_buffer, size_of_list, size_of_text, view_at};
use crate::heap::{SLOTS, at, header, kind_at, read_pair, read_shared, state};
use crate::height::{span_in, without_span};
use crate::origin::{OriginEntry, Origins};
use crate::par;
use crate::set::{COUNT, FLAT, LAYERS};
use crate::shape::Shapes;
use crate::sys::CODE_START;
use crate::table::spread;
use crate::word::*;

/// The processor waits for the memory of so many objects at the same time.
const BATCH: usize = 8;
/// How many closures `Marker::last` has.
const LAST: usize = 1 << 13;
/// The parts of a `Weight`: the bytes of a value, of an attribute, and of a place in a list or an `Env` of Nix.
const VALUE: usize = 16;
const ATTRIBUTE: usize = 16;
const PLACE: usize = 8;
/// How much work a marker gives to another one, at most and at least.
const MOST_GIVEN: usize = 1 << 12;
const LEAST_GIVEN: usize = 1 << 5;
/// A marker looks at so many cells of a long object before it goes on with what it found there. The rest waits as one entry, so a
/// marker needs little memory of its own. The system does not get such memory back from each thread.
pub(super) const MANY_CELLS: usize = 1 << 12;
/// For `Ground::seen_origins`. `SEEN` can mean that nobody knows yet whether there is a new list.
const SEEN: u8 = 1;
const SEEN_WITHOUT_LIST: u8 = 2;

/// What all markers use.
pub(super) struct Ground<'v> {
    pub shapes: &'v Shapes,
    pub code: &'v Code,
    pub origins: &'v Origins,
    pub uses: &'v Uses,
    pub objects: Area,
    pub thunks: Area,
    /// The builtins whose first argument is the number of an origin.
    pub readers: [Word; 2],
    pub seen_origins: Vec<AtomicU8>,
    pub cuts: Mutex<Cuts>,
    /// By the numbers of the errors: whether a thunk has it.
    failures: Vec<AtomicU8>,
    /// By the numbers of the shapes: whether something has it. Only if this collection frees shapes and pairs of origins.
    used_shapes: Option<Vec<AtomicU8>>,
    /// The logs of the helpers, if this collection looks for what nobody needs of them: see `effects::Needed`.
    logs: Option<&'v Table>,
    /// The spans that live thunks still need.
    spans: Mutex<Vec<u32>>,
    seen: AtomicUsize,
}

// SAFETY: the evaluator does not run, so nobody changes a table. `Uses`, the areas and `cuts` are for several threads.
unsafe impl Sync for Ground<'_> {}

/// What a marker still has to do.
#[derive(Default)]
pub(super) struct Work {
    /// Marked, but not looked at.
    open: Vec<Word>,
    /// Places with a thunk that had no mark.
    places: Vec<Place>,
    /// What some code needs of a frame: a part of the groups of `Uses`, and the frame.
    closures: Vec<(Range<u32>, Word)>,
    /// The other cells of long objects: the first place, and how many.
    cells: Vec<(Place, usize)>,
}

#[derive(Clone, Copy)]
struct Place(*mut Word);

// SAFETY: a place in the heap or on a stack. See the head of this file.
unsafe impl Send for Place {}

pub(super) struct Marker<'v, const MANY: bool> {
    pub ground: &'v Ground<'v>,
    pub roots: Roots,
    work: Work,
    /// What views show of objects that had no mark.
    parts: Vec<Part>,
    /// The last closures, because many have the same code and the same frame.
    last: Vec<u64>,
    /// New frames around old ones: see `old.rs`.
    pub(super) whole_frames: HashSet<Word>,
    /// What this marker saw and did not add to `Ground::seen` and `Ground::spans`.
    weight: usize,
    spans: Vec<u32>,
}

/// Removes the last `count` entries of a list, and gives them to `run`.
#[inline(always)]
fn pop_all<T, U: Copy>(list: &mut Vec<T>, near: &mut [U; BATCH], mut read: impl FnMut(T) -> U) -> usize {
    let count = list.len().min(BATCH);
    for (near, entry) in near.iter_mut().zip(list.drain(list.len() - count..)) {
        *near = read(entry);
    }
    count
}

/// The number of words of an object.
#[inline(always)]
pub(super) unsafe fn size_of_object(shapes: &Shapes, object: *mut u32) -> usize {
    const SET: u8 = Kind::Set as u8;
    const LIST: u8 = Kind::List as u8;
    const LAMBDA: u8 = Kind::Lambda as u8;
    const STR: u8 = Kind::Str as u8;
    const PATH: u8 = Kind::Path as u8;
    const PAP: u8 = Kind::Pap as u8;
    const FRAME: u8 = Kind::Frame as u8;
    const MAPPED: u8 = Kind::Mapped as u8;
    const OVERLAY: u8 = Kind::Overlay as u8;
    const BUFFER: u8 = Kind::Buffer as u8;
    let (head, second) = unsafe { read_pair(object) };
    let x = (head >> 8) as usize;
    match head as u8 {
        SET => SLOTS + shapes.size(second) as usize,
        MAPPED => SLOTS + shapes.size(second) as usize + 2,
        LIST => size_of_list(x as u32, second),
        LAMBDA => 2,
        STR | PATH => unsafe { size_of_text(object) },
        PAP | FRAME => SLOTS + x,
        OVERLAY => LAYERS + unsafe { *object.add(COUNT) } as usize,
        BUFFER => unsafe { size_of_buffer(object) },
        _ => {
            debug_assert!(head == header(Kind::Float, 0) || head == header(Kind::Big, 0), "header {head:#x}");
            4
        }
    }
}

impl<'v> Ground<'v> {
    pub fn new(
        (shapes, code, origins): (&'v Shapes, &'v Code, &'v Origins),
        uses: &'v Uses,
        (objects, thunks): (Area, Area),
        readers: [Word; 2],
        failures: usize,
        frees_shapes: bool,
        logs: Option<&'v Table>,
    ) -> Ground<'v> {
        let unseen = |count: usize| {
            // SAFETY: a zero is a number of this type, and the system gives a large part without a write.
            unsafe { std::mem::transmute::<Vec<u8>, Vec<AtomicU8>>(vec![0; count]) }
        };
        Ground {
            shapes,
            code,
            origins,
            uses,
            objects,
            thunks,
            readers,
            seen_origins: unseen(origins.len()),
            cuts: Mutex::default(),
            failures: unseen(failures),
            used_shapes: frees_shapes.then(|| unseen(shapes.len())),
            logs,
            spans: Mutex::default(),
            seen: AtomicUsize::new(0),
        }
    }

    /// A thunk has the error with this number. Two arguments of an application can look like such a thunk, with any number.
    #[cold]
    pub fn note_failure(&self, number: u32) {
        if let Some(seen) = self.failures.get(number as usize) {
            seen.store(1, Ordering::Relaxed);
        }
    }

    /// By the numbers of the errors: whether a thunk has it.
    pub fn failures(&self) -> Vec<bool> {
        self.failures.iter().map(|seen| seen.load(Ordering::Relaxed) != 0).collect()
    }

    /// Something has a set with this shape word, or the shape itself.
    #[inline(always)]
    pub fn note_shape(&self, shape: u32) {
        if let Some(used) = &self.used_shapes {
            note_in(used, shape);
        }
    }

    pub fn frees_shapes(&self) -> bool {
        self.used_shapes.is_some()
    }

    /// Whether something has the shape, by its number. `None` if nobody looked.
    pub fn used_shapes(&mut self) -> Option<Vec<AtomicU8>> {
        self.used_shapes.take()
    }

    /// `None` if this collection does not look for them.
    pub fn spans(&mut self) -> Option<Vec<u32>> {
        self.logs.map(|_| std::mem::take(&mut *locked(&self.spans)))
    }

    pub fn used_origins(&mut self) -> Vec<AtomicU8> {
        std::mem::take(&mut self.seen_origins)
    }

    /// The weight of all that has a mark.
    pub fn seen(&self) -> Weight {
        Weight(self.seen.load(Ordering::Relaxed))
    }

    /// Everything that is live has its mark. No word of an old owner in `Moves` is live.
    pub unsafe fn end(self) -> ((Area, Area), Moves) {
        let cuts = self.cuts.into_inner().unwrap_or_else(PoisonError::into_inner);
        let moves = unsafe { cuts.end(&self.objects, |owner| size_of_object(self.shapes, at(owner))) };
        ((self.objects, self.thunks), moves)
    }

    /// Whether a word is one of the new part.
    #[inline(always)]
    pub fn is_new(&self, w: Word) -> bool {
        self.objects.contains(w) || self.thunks.contains(w)
    }

    /// Whether something of the new part has a mark. Everything else is live.
    pub fn is_live(&self, w: Word) -> bool {
        if self.objects.contains(w) { self.objects.has(w) } else { !self.thunks.contains(w) || self.thunks.has(w) }
    }
}

impl<'v, const MANY: bool> Marker<'v, MANY> {
    pub fn new(ground: &'v Ground<'v>) -> Marker<'v, MANY> {
        Marker {
            ground,
            roots: Roots::default(),
            work: Work::default(),
            parts: Vec::new(),
            last: vec![0; LAST],
            whole_frames: HashSet::new(),
            weight: 0,
            spans: Vec::new(),
        }
    }

    /// Reads a cell. Another marker can write the value of its thunk now.
    #[inline(always)]
    pub(super) unsafe fn read(place: *mut Word) -> Word {
        unsafe { if MANY { par::read(place) } else { *place } }
    }

    /// Marks the word of a value or of a cell.
    #[inline(always)]
    pub fn word(&mut self, w: Word) {
        let ground = self.ground;
        let is_unknown = if ground.objects.contains(w) {
            ground.objects.mark::<MANY>(w)
        } else {
            ground.thunks.contains(w) && ground.thunks.mark::<MANY>(w)
        };
        if is_unknown {
            self.work.open.push(w);
        }
    }

    /// Marks what a place has. The place can get the value of its thunk.
    #[inline(always)]
    pub(super) unsafe fn cell(&mut self, place: *mut Word) {
        let ground = self.ground;
        let w = unsafe { Self::read(place) };
        if ground.objects.contains(w) {
            if ground.objects.mark::<MANY>(w) {
                self.work.open.push(w);
            }
        } else if ground.thunks.contains(w) && !ground.thunks.has(w) {
            self.work.places.push(Place(place));
        }
    }

    /// Marks what a place outside of the new part has.
    #[inline(always)]
    pub unsafe fn root(&mut self, place: *mut Word) {
        if self.ground.is_new(unsafe { Self::read(place) }) {
            self.roots.push(place);
            unsafe { self.cell(place) };
        }
    }

    /// As `root`, for a place whose thunk must stay one.
    pub unsafe fn root_word(&mut self, place: *mut Word) {
        let w = unsafe { Self::read(place) };
        if self.ground.is_new(w) {
            self.roots.push(place);
            self.word(w);
        }
    }

    /// As `root`, for the word of a frame.
    pub unsafe fn root_frame(&mut self, place: *mut Word) {
        let frame = unsafe { *place };
        if self.ground.is_new(frame) {
            self.roots.push(place);
            unsafe { self.frame(frame) };
        }
    }

    /// Marks a frame without its slots.
    #[inline(always)]
    pub(super) unsafe fn frame(&mut self, frame: Word) {
        if self.ground.objects.contains(frame) {
            self.frame_with(frame, unsafe { *at(frame) });
        }
    }

    #[inline(always)]
    fn frame_with(&mut self, frame: Word, header: u32) {
        debug_assert_eq!(header as u8, Kind::Frame as u8);
        if self.ground.objects.mark::<MANY>(frame) {
            let count = (header >> 8) as usize;
            self.ground.objects.cover::<MANY>(frame, (SLOTS + count).div_ceil(2));
            self.weight += PLACE * (1 + count);
        }
    }

    /// The code goes on at `pc` with the frame at `place` and the operand stack below `sp`.
    pub unsafe fn code_at(&mut self, pc: u32, place: *mut Word, sp: *mut u32) {
        let ground = self.ground;
        let open = ground.uses.open_at(ground.code, pc);
        unsafe {
            for i in 1..=open.height as usize {
                self.root(sp.sub(i));
            }
            self.root_frame(place);
            let mut frame = *place;
            for slots in &open.frames {
                self.slots(frame, slots);
                frame = self.outer(frame);
            }
            self.used(ground.uses.of(ground.code, open.body), frame);
        }
    }

    /// Marks some slots of a frame.
    #[inline(always)]
    unsafe fn slots(&mut self, frame: Word, slots: &[u32]) {
        let first = at(frame).wrapping_add(SLOTS);
        let is_new = self.ground.objects.contains(frame);
        for &slot in slots {
            let place = first.wrapping_add(slot as usize);
            unsafe { if is_new { self.cell(place) } else { self.root(place) } }
        }
    }

    /// Marks and returns the frame around a frame.
    #[inline(always)]
    unsafe fn outer(&mut self, frame: Word) -> Word {
        unsafe {
            let place = at(frame).add(1);
            if self.ground.is_new(frame) {
                self.frame(*place)
            } else {
                self.root_frame(place)
            }
            *place
        }
    }

    /// Marks what some code needs of a frame and of the frames around it. A frame on the operand stack is possible.
    #[inline(always)]
    pub(super) unsafe fn used(&mut self, groups: Range<u32>, mut frame: Word) {
        let ground = self.ground;
        let mut depth = 0;
        for &group in ground.uses.groups(groups) {
            unsafe {
                while depth < group.depth {
                    frame = self.outer(frame);
                    depth += 1;
                }
                let is_new = ground.objects.contains(frame);
                if !is_new && at(frame).addr() >= CODE_START {
                    // `old.rs` marks all that an old frame has, and the frames around it are old, too.
                    return;
                }
                if group.is_large() && is_new && self.is_last(1 << 63 | (group.start as u64) << 32, frame) {
                    continue;
                }
                self.frame(frame);
                self.slots(frame, ground.uses.slots(group));
            }
        }
    }

    /// Whether the same code and the same frame came a short time ago. If not, they are the last ones now.
    #[inline(always)]
    fn is_last(&mut self, code: u64, frame: Word) -> bool {
        let key = code | frame as u64;
        let last = &mut self.last[spread(key) as usize % LAST];
        std::mem::replace(last, key) == key
    }

    /// What the code of a body needs of its frame.
    #[inline(always)]
    pub(super) fn closure(&mut self, b: BodyId, frame: Word) {
        let ground = self.ground;
        if !ground.objects.contains(frame) {
            return;
        }
        let groups = ground.uses.of(ground.code, b);
        if !groups.is_empty() && !self.is_last((groups.start as u64) << 32, frame) {
            self.work.closures.push((groups, frame));
        }
    }

    /// Reads the old part, and goes on until nothing is left, with the help of the crew.
    pub unsafe fn finish(&mut self, old: &[Piece], crew: Crew) {
        if !MANY {
            old.iter().for_each(|piece| unsafe { self.old_piece(piece) });
            while unsafe { self.step() } {}
            return self.add_weight();
        }
        let next = AtomicUsize::new(0);
        let (ground, pool, roots) =
            (self.ground, Pool::new(std::mem::take(&mut self.work)), Mutex::new(Roots::default()));
        crew.together(|| {
            let mut marker = Marker::<MANY>::new(ground);
            if pool.enter() {
                while let Some(piece) = old.get(next.fetch_add(1, Ordering::Relaxed)) {
                    unsafe {
                        marker.old_piece(piece);
                        marker.finish_with(&pool);
                    }
                }
                while let Some(work) = pool.take() {
                    marker.work = work;
                    unsafe { marker.finish_with(&pool) };
                }
            }
            marker.add_weight();
            locked(&roots).append(marker.roots);
        });
        self.roots.append(std::mem::take(&mut locked(&roots)));
    }

    fn add_weight(&mut self) {
        self.ground.seen.fetch_add(std::mem::take(&mut self.weight), Ordering::Relaxed);
        if !self.spans.is_empty() {
            locked(&self.ground.spans).append(&mut self.spans);
        }
    }

    /// A live thunk of the new part has a span. If the main thread has used that, only the height counts.
    #[cold]
    #[inline(never)]
    unsafe fn span(&mut self, w: Word, state: u32) {
        if let (Some(logs), Some(number)) = (self.ground.logs, span_in(state)) {
            let span = logs.span(number);
            if logs.is_used(span) {
                // SAFETY: only this marker looks at the thunk. Another one can read its state.
                unsafe { par::publish(at(w), without_span(state, span.height)) };
            } else {
                self.spans.push(number);
            }
        }
    }

    /// The same for a thunk of the old part, or for two arguments that look like one. Nobody may write to these.
    #[cold]
    #[inline(never)]
    pub(super) fn old_span(&mut self, state: u32) {
        if self.ground.logs.is_some() {
            self.spans.extend(span_in(state));
        }
    }

    /// Does its own work, and gives parts of it to those that have none.
    unsafe fn finish_with(&mut self, pool: &Pool<Work>) {
        while unsafe { self.step() } {
            if pool.is_hungry()
                && let Some(part) = self.work.part()
            {
                pool.give(part);
            }
        }
    }

    /// Does a part of the work. It reads the start of several objects before it looks at them.
    #[inline(always)]
    unsafe fn step(&mut self) -> bool {
        unsafe {
            if !self.work.closures.is_empty() {
                self.finish_closures();
            } else if !self.work.places.is_empty() {
                self.finish_places();
            } else if !self.work.open.is_empty() {
                self.finish_words();
            } else if !self.work.cells.is_empty() {
                self.finish_cells();
            } else if !self.parts.is_empty() {
                self.finish_parts();
            } else {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    unsafe fn finish_closures(&mut self) {
        let mut near = [((0, 0), 0, 0); BATCH];
        let count = pop_all(&mut self.work.closures, &mut near, |(groups, frame)| {
            ((groups.start, groups.end), frame, unsafe { *at(frame) })
        });
        for &((start, end), frame, header) in &near[..count] {
            self.frame_with(frame, header);
            unsafe { self.used(start..end, frame) };
        }
    }

    #[inline(always)]
    unsafe fn finish_places(&mut self) {
        let mut near = [(Place(std::ptr::null_mut()), 0, (0, 0)); BATCH];
        let count = pop_all(&mut self.work.places, &mut near, |place| {
            // Another place can have had the same thunk, or this one is there twice. So it can have a value now.
            let w = unsafe { Self::read(place.0) };
            (place, w, if is_thunk(w) { unsafe { read_shared::<MANY>(at(w)) } } else { (state::DONE, w) })
        });
        for &(place, w, (state, second)) in &near[..count] {
            if state == state::DONE {
                unsafe { if MANY { par::publish(place.0, second) } else { *place.0 = second } };
                self.word(second);
            } else if self.ground.thunks.mark::<MANY>(w) {
                unsafe { self.thunk(w, state, second) };
            }
        }
    }

    #[inline(always)]
    unsafe fn finish_words(&mut self) {
        let mut near = [(0, (0, 0)); BATCH];
        let count = pop_all(&mut self.work.open, &mut near, |w| (w, unsafe { read_shared::<MANY>(at(w)) }));
        for &(w, (head, second)) in &near[..count] {
            unsafe { if is_thunk(w) { self.thunk(w, head, second) } else { self.object(w, head, second) } }
        }
    }

    /// What the views of some objects show. If something else needs such an object, it has a mark, and all of it stays.
    #[cold]
    #[inline(never)]
    unsafe fn finish_parts(&mut self) {
        let ground = self.ground;
        let mut new = Vec::new();
        {
            let mut cuts = locked(&ground.cuts);
            for part in self.parts.drain(..) {
                if !ground.objects.has(part.owner) {
                    cuts.add(part, &mut new);
                }
            }
        }
        for Part { owner, is_text, units } in new {
            if !is_text {
                self.work.cells.push((Place(at(owner).wrapping_add(units.start)), units.len()));
            }
        }
    }

    #[inline(always)]
    unsafe fn thunk(&mut self, w: Word, state: u32, second: Word) {
        let ground = self.ground;
        self.weight += VALUE;
        if state & 3 == state::DONE {
            ground.thunks.cover::<MANY>(w, 1);
            self.word(second);
            if state >= FIRST_IMMEDIATE {
                unsafe { self.span(w, state) };
            }
        } else if state & 3 == state::APPLY || state & state::BUSY_APPLY != 0 {
            unsafe { self.application(w, par::argument_count(state) as usize) };
        } else {
            ground.thunks.cover::<MANY>(w, 1);
            if state == state::FAILED {
                ground.note_failure(second);
            } else {
                self.closure(state >> 2, second);
            }
        }
    }

    unsafe fn application(&mut self, w: Word, count: usize) {
        self.ground.thunks.cover::<MANY>(w, units_of_application(count));
        unsafe {
            let words = at(w).add(1);
            if self.ground.readers.contains(&Self::read(words)) {
                self.origin(small_int(Self::read(words.add(1))) as OriginId);
            }
            for i in 0..=count {
                self.cell(words.add(i));
            }
        }
    }

    /// Marks what the aliases with live thunks need. False if there was nothing new.
    pub fn aliases(&mut self, aliases: &mut Aliases) -> bool {
        let targets = aliases.targets(|thunk| self.ground.is_live(thunk));
        targets.into_iter().for_each(|target| self.word(target));
        !self.work.open.is_empty()
    }

    /// Marks the lists that a position needs.
    #[inline(always)]
    pub fn origin(&mut self, origin: OriginId) -> bool {
        if origin == 0 {
            return false;
        }
        match self.ground.seen_origins[origin as usize].load(Ordering::Relaxed) {
            0 => self.new_origin(origin),
            seen => seen != SEEN_WITHOUT_LIST,
        }
    }

    #[inline(never)]
    fn new_origin(&mut self, mut origin: OriginId) -> bool {
        let ground = self.ground;
        let (first, mut has_list) = (origin, false);
        while origin != 0 {
            let place = &ground.seen_origins[origin as usize];
            if let Err(seen) = place.compare_exchange(0, SEEN, Ordering::Relaxed, Ordering::Relaxed) {
                has_list |= seen != SEEN_WITHOUT_LIST;
                break;
            }
            origin = match ground.origins.entry(origin) {
                OriginEntry::Pair { left, right, right_shape } => {
                    ground.note_shape(right_shape);
                    has_list |= self.origin(right);
                    left
                }
                OriginEntry::Value(origin) | OriginEntry::Name { left: origin, .. } => origin,
                OriginEntry::Each(list) => {
                    has_list |= ground.is_new(list);
                    self.word(list);
                    0
                }
                _ => 0,
            }
        }
        if !has_list {
            ground.seen_origins[first as usize].store(SEEN_WITHOUT_LIST, Ordering::Relaxed);
        }
        has_list
    }

    #[inline(always)]
    unsafe fn object(&mut self, w: Word, head: u32, second: Word) {
        let ground = self.ground;
        unsafe {
            let object = at(w);
            let kind = head as u8;
            if kind == Kind::Overlay as u8 && *object.add(FLAT) != 0 {
                // The other layers do not count any more.
                *object.add(COUNT) = 1;
                *object.add(LAYERS) = *object.add(FLAT);
            }
            let words = size_of_object(ground.shapes, object);
            self.weight += VALUE;
            if kind == Kind::Mapped as u8 {
                self.weight += (ATTRIBUTE + VALUE) * words;
                ground.note_shape(second);
                self.origin(head >> 8);
                return self.mapped(w, words);
            }
            ground.objects.cover::<MANY>(w, words.div_ceil(2));
            let cells = if kind == Kind::Set as u8 {
                self.weight += ATTRIBUTE * words;
                ground.note_shape(second);
                self.origin(head >> 8);
                SLOTS..words
            } else if kind == Kind::List as u8 {
                self.owner(object);
                self.weight += PLACE * words;
                items_in_list(head >> 8, second)
            } else if kind == Kind::Lambda as u8 {
                return self.closure(head >> 8, second);
            } else if kind == Kind::Pap as u8 {
                self.weight += VALUE * words;
                1..words
            } else if kind == Kind::Overlay as u8 {
                ground.note_shape(second);
                self.origin(head >> 8);
                LAYERS..words
            } else if kind == Kind::Str as u8 {
                self.weight += words * 4;
                return self.owner(object);
            } else if kind == Kind::Buffer as u8 {
                items_in_buffer(object)
            } else {
                debug_assert!(kind != Kind::Frame as u8);
                return;
            };
            if cells.len() > MANY_CELLS {
                return self.work.cells.push((Place(object.add(cells.start)), cells.len()));
            }
            for i in cells {
                self.cell(object.add(i));
            }
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn finish_cells(&mut self) {
        let Some((first, count)) = self.work.cells.pop() else { return };
        let now = count.min(MANY_CELLS);
        if now < count {
            self.work.cells.push((Place(first.0.wrapping_add(now)), count - now));
        }
        for i in 0..now {
            unsafe { self.cell(first.0.add(i)) };
        }
    }

    /// For a loop over many places, after `MANY_CELLS` of them.
    #[cold]
    #[inline(never)]
    pub(super) unsafe fn finish_some(&mut self) {
        while self.work.places.len() + self.work.open.len() >= MANY_CELLS {
            unsafe { self.step() };
        }
    }

    /// Notes what has the content of a text or of a list, if it is a view.
    #[inline(always)]
    unsafe fn owner(&mut self, object: *mut u32) {
        unsafe {
            if let Some(View { owner, first, len }) = view_at(object)
                && self.ground.objects.contains(owner)
                && !self.ground.objects.has(owner)
            {
                let is_text = kind_at(object) == Kind::Str as u32;
                self.weight += len * if is_text { 1 } else { PLACE };
                self.parts.push(Part { owner, is_text, units: first..first + len });
            }
        }
    }

    /// A set whose cells are made when somebody reads them. Without a hole, it is a plain set from now on.
    unsafe fn mapped(&mut self, w: Word, words: usize) {
        let ground = self.ground;
        unsafe {
            let object = at(w);
            let (mut has_holes, end) = (false, words - 2);
            for i in SLOTS..end {
                if *object.add(i) == HOLE { has_holes = true } else { self.cell(object.add(i)) }
            }
            if !has_holes {
                par::publish(object, header(Kind::Set, *object >> 8));
                return ground.objects.cover::<MANY>(w, end.div_ceil(2));
            }
            ground.objects.cover::<MANY>(w, words.div_ceil(2));
            let (f, source) = (*object.add(end), *object.add(end + 1));
            if is_obj(f) && kind_at(at(f)) == Kind::Frame as u32 {
                self.frame(f);
                self.used(ground.uses.of_literal(ground.code, source), f);
            } else {
                self.word(f);
                self.word(source);
            }
        }
    }
}

#[inline(never)]
fn note_in(used: &[AtomicU8], number: u32) {
    // An overlay whose names nobody needed yet has a word that is no shape.
    if let Some(used) = used.get(number as usize) {
        used.store(1, Ordering::Relaxed);
    }
}

/// The units of a thunk that applies a function to so many arguments.
#[inline(always)]
pub(super) fn units_of_application(count: usize) -> usize {
    (SLOTS + count).div_ceil(2)
}

impl Work {
    /// A part of a large work, for another marker.
    fn part(&mut self) -> Option<Work> {
        fn half<T>(list: &mut Vec<T>) -> Vec<T> {
            list.split_off(list.len() - (list.len() / 2).min(MOST_GIVEN))
        }
        if self.open.len() + self.places.len() + self.closures.len() < LEAST_GIVEN {
            let (first, count) = self.cells.last_mut().filter(|cells| cells.1 >= MANY_CELLS)?;
            let kept = *count / 2;
            let rest = (Place(first.0.wrapping_add(kept)), *count - kept);
            *count = kept;
            return Some(Work { cells: vec![rest], ..Work::default() });
        }
        let (open, places, closures) = (half(&mut self.open), half(&mut self.places), half(&mut self.closures));
        Some(Work { open, places, closures, cells: Vec::new() })
    }
}
