//! The old part of the heap: what native code can hold. It stays as it is, but it can have words of the new part.
//!
//! Code writes to an old object or thunk only in these places: the value of a thunk, a slot that gets the value of its thunk,
//! a hole of a mapped set, the layers of an overlay, the slots of a frame, and the free room of a buffer.
//!
//! With several threads, that is not all. Each one fills its own part of the heap, so a list in the old part can be younger than
//! its items in the new part. Then all words count (`is_mixed`), also the arguments of applications that are done. But a collection
//! ends the parts of all threads. So it finds all these words, and later ones only read the pieces that had one: see `Crossings`.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use super::mark::{MANY_CELLS, Marker, size_of_object};
use super::slide::DEAD;
use crate::heap::views::{items_in_buffer, items_in_list, owner_of_view};
use crate::heap::{EndWords, FIRST_OBJECT, SLOTS, at, read_pair, read_shared, state};
use crate::par;
use crate::set::{FLAT, LAYERS};
use crate::word::*;

/// A piece of the old part. No object lies over its border.
pub(super) struct Piece {
    words: Range<Word>,
    is_mixed: bool,
    /// Whether a word for which `is_mixed` is necessary is one of the new part.
    crosses: AtomicBool,
}

/// For some fences, the pieces before it that have words of what comes after it, in places that never change.
#[derive(Default)]
pub(super) struct Crossings(Vec<Crossing>);

struct Crossing {
    fence: EndWords,
    pieces: Vec<Range<Word>>,
}

impl Crossings {
    /// More fences than that are rare: most collections have the one of the collection before, or a higher one.
    const MOST: usize = 16;

    /// The pieces before a fence. `borders` are places where an object starts.
    pub fn pieces(&mut self, borders: &[EndWords], fence: EndWords, is_mixed: bool) -> Vec<Piece> {
        const MOST_THUNKS: usize = 1 << 17;
        // What lies after the fence moves.
        self.forget_after(fence);
        let start = EndWords { objects: FIRST_OBJECT, thunks: FIRST_THUNK };
        let (known, crossing) = self.0.last().map_or((start, &[][..]), |last| (last.fence, &last.pieces));
        let mut objects: Vec<Word> = borders.iter().map(|border| border.objects).collect();
        objects.extend([FIRST_OBJECT, known.objects, fence.objects]);
        let mut thunks: Vec<Word> = (FIRST_THUNK..fence.thunks).step_by(MOST_THUNKS).collect();
        thunks.extend([known.thunks, fence.thunks]);
        let mut all = Vec::new();
        for (borders, known, fence) in
            [(&mut objects, known.objects, fence.objects), (&mut thunks, known.thunks, fence.thunks)]
        {
            borders.retain(|&border| border <= fence);
            borders.sort_unstable();
            borders.dedup();
            all.extend(borders.windows(2).map(|pair| {
                let words = pair[0]..pair[1];
                let is_crossing = |piece: &Range<Word>| piece.start < words.end && words.start < piece.end;
                let is_mixed = is_mixed && (words.start >= known || crossing.iter().any(is_crossing));
                Piece { words, is_mixed, crosses: AtomicBool::new(false) }
            }));
        }
        all
    }

    /// After a collection that has read all pieces before the fence. What was live after it ends at `end` now.
    pub fn note_collection(&mut self, pieces: Vec<Piece>, fence: EndWords, end: EndWords) {
        let crossing = pieces.into_iter().filter(|piece| piece.crosses.load(Ordering::Relaxed));
        self.note(fence, crossing.map(|piece| piece.words).collect());
        // All that is there now is older than what comes later.
        self.note(end, Vec::new());
    }

    /// Only these pieces before the fence can have such words.
    pub fn note(&mut self, fence: EndWords, pieces: Vec<Range<Word>>) {
        self.0.pop_if(|last| last.fence == fence);
        if self.0.len() == Crossings::MOST {
            self.0.remove(0);
        }
        self.0.push(Crossing { fence, pieces });
    }

    fn forget_after(&mut self, fence: EndWords) {
        self.0.retain(|known| known.fence.objects <= fence.objects && known.fence.thunks <= fence.thunks);
    }

    pub fn forget(&mut self) {
        self.0.clear();
    }
}

impl<const MANY: bool> Marker<'_, MANY> {
    /// Marks what the old part has.
    pub unsafe fn old_piece(&mut self, piece: &Piece) {
        let Piece { ref words, is_mixed, .. } = *piece;
        let crosses = unsafe {
            if is_thunk(words.start) { self.old_thunks(words, is_mixed) } else { self.old_objects(words, is_mixed) }
        };
        piece.crosses.store(crosses, Ordering::Relaxed);
    }

    /// Whether something crosses the fence that only counts with `is_mixed`.
    unsafe fn old_objects(&mut self, words: &Range<Word>, is_mixed: bool) -> bool {
        let mut w = words.start;
        let mut crosses = false;
        while w < words.end {
            unsafe {
                let object = at(w);
                let words = size_of_object(self.ground.shapes, object);
                let kind = *object as u8;
                let cells = if kind == Kind::Set as u8 || kind == Kind::Frame as u8 {
                    SLOTS..words
                } else if kind == Kind::Mapped as u8 {
                    self.old_source(object.add(words - 2));
                    SLOTS..words - 2
                } else if kind == Kind::Overlay as u8 {
                    self.root(object.add(FLAT));
                    LAYERS..words
                } else if kind == Kind::Buffer as u8 {
                    self.old_items(object, items_in_buffer(object));
                    0..0
                } else {
                    0..0
                };
                if self.ground.frees_shapes()
                    && (kind == Kind::Set as u8 || kind == Kind::Mapped as u8 || kind == Kind::Overlay as u8)
                {
                    let (head, shape) = read_pair(object);
                    self.ground.note_shape(shape);
                    self.origin(head >> 8);
                }
                if is_mixed && kind == Kind::Frame as u8 {
                    self.clear_frame_words(object.add(SLOTS), words - SLOTS);
                }
                for i in cells {
                    self.root(object.add(i));
                }
                if is_mixed {
                    let known = self.roots.count();
                    crosses |= self.rest_of_object(object, words) || self.roots.count() != known;
                }
                w += words.div_ceil(2) as u32;
            }
        }
        assert!(w == words.end, "an object lies over the border");
        crosses
    }

    /// What a mapped set has for its holes.
    unsafe fn old_source(&mut self, place: *mut Word) {
        unsafe {
            let f = Self::read(place);
            if self.ground.is_new(f) && !is_thunk(f) && par::read(at(f)) as u8 == Kind::Frame as u8 {
                self.root_frame(place);
                let groups = self.ground.uses.of_literal(self.ground.code, *place.add(1));
                self.used(groups, f);
            } else {
                self.root(place);
                self.root(place.add(1));
            }
        }
    }

    /// The words that are older than the object, if one thread made both. True if its origin has a new list.
    unsafe fn rest_of_object(&mut self, object: *mut u32, words: usize) -> bool {
        unsafe {
            let (head, second) = read_pair(object);
            let kind = head as u8;
            let cells = if kind == Kind::List as u8 {
                self.old_owner(object);
                items_in_list(head >> 8, second)
            } else if kind == Kind::Pap as u8 {
                1..words
            } else {
                if kind == Kind::Str as u8 {
                    self.old_owner(object);
                } else if kind == Kind::Lambda as u8 {
                    self.old_closure(head >> 8, object.add(1));
                } else if kind == Kind::Frame as u8 {
                    self.outer_frames(object.add(1));
                } else if kind == Kind::Set as u8 || kind == Kind::Mapped as u8 || kind == Kind::Overlay as u8 {
                    return self.origin(head >> 8);
                }
                return false;
            };
            self.old_items(object, cells);
            false
        }
    }

    unsafe fn old_owner(&mut self, object: *mut u32) {
        unsafe {
            if let Some(owner) = owner_of_view(object) {
                self.root(owner);
            }
        }
    }

    unsafe fn old_items(&mut self, object: *mut u32, items: Range<usize>) {
        for first in items.clone().step_by(MANY_CELLS) {
            unsafe {
                (first..items.end.min(first + MANY_CELLS)).for_each(|i| self.old_item(object.add(i)));
                self.finish_some();
            }
        }
    }

    /// As `root`, but a thunk that is done becomes its value at once.
    unsafe fn old_item(&mut self, place: *mut Word) {
        unsafe {
            let w = *place;
            if self.ground.is_new(w) && is_thunk(w) {
                let (state, second) = read_shared::<MANY>(at(w));
                if state == state::DONE {
                    *place = second;
                }
            }
            self.root(place);
        }
    }

    unsafe fn old_closure(&mut self, body: BodyId, place: *mut Word) {
        unsafe {
            self.root_frame(place);
            self.closure(body, *place);
        }
    }

    /// Marks all that the new frames around an old one have. Nobody knows which code uses the old one.
    unsafe fn outer_frames(&mut self, place: *mut Word) {
        unsafe {
            self.root_frame(place);
            let mut frame = *place;
            while self.ground.is_new(frame) && self.whole_frames.insert(frame) {
                let object = at(frame);
                self.frame(frame);
                let count = (*object >> 8) as usize;
                self.clear_frame_words(object.add(SLOTS), count);
                for i in 0..count {
                    self.cell(object.add(SLOTS + i));
                }
                frame = *object.add(1);
            }
        }
    }

    /// A slot that nothing has filled yet has a word from the operand stack, which can be the one of a frame. No code reads it.
    unsafe fn clear_frame_words(&mut self, slots: *mut Word, count: usize) {
        for i in 0..count {
            unsafe {
                let slot = slots.add(i);
                let w = Self::read(slot);
                if self.ground.is_new(w) && !is_thunk(w) && par::read(at(w)) as u8 == Kind::Frame as u8 {
                    if MANY { par::publish(slot, DEAD) } else { *slot = DEAD }
                }
            }
        }
    }

    /// The same for thunks. A thunk that waits was made after all that it has.
    ///
    /// The arguments of an application that is done stay behind it, two in each unit. The first one can look like the state of a
    /// thunk that is done, but only if it is no word of the new part. No state is a word of the new part.
    unsafe fn old_thunks(&mut self, words: &Range<Word>, is_mixed: bool) -> bool {
        let mut crosses = false;
        for first in words.clone().step_by(MANY_CELLS) {
            for w in first..words.end.min(first + MANY_CELLS as u32) {
                unsafe {
                    let thunk = at(w);
                    if *thunk & 3 == state::DONE && !self.ground.is_new(*thunk) {
                        self.root(thunk.add(1));
                        if *thunk >= FIRST_IMMEDIATE {
                            self.old_span(*thunk);
                        }
                    } else if *thunk == state::FAILED {
                        self.ground.note_failure(*thunk.add(1));
                    } else if is_mixed {
                        let known = self.roots.count();
                        crosses |= self.old_unit(thunk) || self.roots.count() != known;
                    } else if self.ground.frees_shapes() && self.ground.readers.contains(&*thunk.add(1)) {
                        self.origin(small_int(*thunk.add(2)) as OriginId);
                    }
                }
            }
            unsafe { self.finish_some() };
        }
        crosses
    }

    /// The first two words of a thunk that waits, or two arguments. Only a thunk with code has the word of a frame. True if an
    /// origin has a new list.
    unsafe fn old_unit(&mut self, unit: *mut u32) -> bool {
        unsafe {
            let (state, second) = read_shared::<MANY>(unit);
            if state == state::FAILED {
                return false;
            }
            let is_reader = self.ground.readers.contains(&second);
            let has_new_list = is_reader && self.origin(small_int(*unit.add(2)) as OriginId);
            self.root(unit);
            if !self.ground.is_new(second) {
                return has_new_list;
            }
            if !is_thunk(second) && par::read(at(second)) as u8 == Kind::Frame as u8 {
                debug_assert!(state < FIRST_OBJECT && state & 3 != state::APPLY, "a thunk with code");
                self.old_closure(state >> 2, unit.add(1));
            } else {
                self.root(unit.add(1));
            }
            has_new_list
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: EndWords = EndWords { objects: FIRST_OBJECT, thunks: FIRST_THUNK };

    fn after(words: Word) -> EndWords {
        EndWords { objects: FIRST_OBJECT + words, thunks: FIRST_THUNK + words }
    }

    /// Where the pieces with `is_mixed` start, counted from the first word.
    fn mixed(pieces: &[Piece]) -> (Vec<Word>, Vec<Word>) {
        let mixed = pieces.iter().filter(|piece| piece.is_mixed).map(|piece| piece.words.start);
        let (thunks, objects): (Vec<Word>, Vec<Word>) = mixed.partition(|&start| start >= FIRST_THUNK);
        (
            objects.iter().map(|start| start - FIRST_OBJECT).collect(),
            thunks.iter().map(|start| start - FIRST_THUNK).collect(),
        )
    }

    #[test]
    fn only_new_and_crossing_pieces_are_mixed() {
        let mut crossings = Crossings::default();
        let borders = [10, 20, 30, 40].map(after);
        let pieces = crossings.pieces(&borders, after(30), true);
        assert_eq!(mixed(&pieces), (vec![0, 10, 20], vec![0]));
        pieces[1].crosses.store(true, Ordering::Relaxed);
        crossings.note_collection(pieces, after(30), after(40));
        // Everything is older than what comes after 40.
        assert_eq!(mixed(&crossings.pieces(&borders, after(40), true)), (vec![], vec![]));
        // The things after 30 moved, but one old piece still has their words.
        assert_eq!(mixed(&crossings.pieces(&borders, after(30), true)), (vec![10], vec![]));
        assert_eq!(mixed(&crossings.pieces(&borders, after(20), true)), (vec![0, 10], vec![0]));
        assert_eq!(mixed(&crossings.pieces(&borders, after(20), false)), (vec![], vec![]));
        assert!(crossings.pieces(&[], START, true).is_empty());
    }
}
