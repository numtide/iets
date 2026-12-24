//! The old part of the heap: what native code can hold. It stays as it is, but it can have words of the new part.
//!
//! Code writes to an old object or thunk only in these places: the value of a thunk, a slot that gets the value of its thunk,
//! a hole of a mapped set, the layers of an overlay, the slots of a frame, and the free room of a buffer.
//!
//! With several threads, that is not all. Each one fills its own part of the heap, so a list in the old part can be younger than
//! its items in the new part. Then all words of the old part count (`is_mixed`), also the arguments of applications that are done.

use super::mark::{Marker, size_of_object};
use super::slide::DEAD;
use crate::heap::views::{items_in_buffer, items_in_list, owner_of_view};
use crate::heap::{FIRST_OBJECT, SLOTS, at, kind_at, read_pair, state};
use crate::set::{FLAT, LAYERS};
use crate::word::*;

impl Marker<'_> {
    /// Marks all that the objects from `first` up to the new part have.
    pub unsafe fn old_objects(&mut self, first: Word, is_mixed: bool) {
        let mut w = first;
        while w < self.objects.first {
            unsafe {
                let object = at(w);
                let words = size_of_object(self.shapes, object);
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
                    for i in items_in_buffer(object) {
                        self.old_item(object.add(i));
                    }
                    0..0
                } else {
                    0..0
                };
                if is_mixed && kind == Kind::Frame as u8 {
                    self.clear_frame_words(object.add(SLOTS), words - SLOTS);
                }
                for i in cells {
                    self.root(object.add(i));
                }
                if is_mixed {
                    self.rest_of_object(object, words);
                }
                w += words.div_ceil(2) as u32;
            }
        }
        assert!(w == self.objects.first, "an object lies over the border");
    }

    /// What a mapped set has for its holes.
    unsafe fn old_source(&mut self, place: *mut Word) {
        unsafe {
            let f = *place;
            if self.is_new(f) && !is_thunk(f) && kind_at(at(f)) == Kind::Frame as u32 {
                self.root_frame(place);
                let groups = self.uses.of_literal(self.code, *place.add(1));
                self.used(groups, f);
            } else {
                self.root(place);
                self.root(place.add(1));
            }
        }
    }

    /// The words that are older than the object, if one thread made both.
    unsafe fn rest_of_object(&mut self, object: *mut u32, words: usize) {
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
                    self.origin(head >> 8);
                }
                return;
            };
            for i in cells {
                self.old_item(object.add(i));
            }
        }
    }

    unsafe fn old_owner(&mut self, object: *mut u32) {
        unsafe {
            if let Some(owner) = owner_of_view(object) {
                self.root(owner);
            }
        }
    }

    /// As `root`, but a thunk that is done becomes its value at once. A long list would need much memory for the roots.
    unsafe fn old_item(&mut self, place: *mut Word) {
        unsafe {
            if self.is_new(*place) && is_thunk(*place) {
                let (state, second) = read_pair(at(*place));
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
            while self.is_new(frame) && self.whole_frames.insert(frame) {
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
                if self.is_new(*slot) && !is_thunk(*slot) && kind_at(at(*slot)) == Kind::Frame as u32 {
                    *slot = DEAD;
                }
            }
        }
    }

    /// The same for thunks. A thunk that waits was made after all that it has.
    ///
    /// The arguments of an application that is done stay behind it, two in each unit. The first one can look like the state of a
    /// thunk that is done, but only if it is no word of the new part. No state is a word of the new part.
    pub unsafe fn old_thunks(&mut self, first: Word, is_mixed: bool) {
        for w in first..self.thunks.first {
            unsafe {
                let thunk = at(w);
                if *thunk & 3 == state::DONE && !self.is_new(*thunk) {
                    self.root(thunk.add(1));
                } else if is_mixed {
                    self.old_unit(thunk);
                }
            }
        }
    }

    /// The first two words of a thunk that waits, or two arguments. Only a thunk with code has the word of a frame.
    unsafe fn old_unit(&mut self, unit: *mut u32) {
        unsafe {
            let (state, second) = read_pair(unit);
            if state == state::FAILED {
                return;
            }
            if self.readers.contains(&second) {
                self.origin(small_int(*unit.add(2)) as OriginId);
            }
            self.root(unit);
            if !self.is_new(second) {
                return;
            }
            if !is_thunk(second) && kind_at(at(second)) == Kind::Frame as u32 {
                debug_assert!(state < FIRST_OBJECT && state & 3 != state::APPLY, "a thunk with code");
                self.old_closure(state >> 2, unit.add(1));
            } else {
                self.root(unit.add(1));
            }
        }
    }
}
