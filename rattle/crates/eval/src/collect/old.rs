//! The old part of the heap: what native code can hold. It stays as it is, but it can have words of the new part.
//!
//! Code writes to an old object or thunk only in these places: the value of a thunk, a slot that gets the value of its thunk,
//! a hole of a mapped set, the layers of an overlay, and the slots of a frame.

use super::mark::{Marker, size_of_object};
use crate::heap::{SLOTS, at, state};
use crate::set::{FLAT, LAYERS};
use crate::word::*;

impl Marker<'_> {
    /// Marks all that the objects from `first` up to the new part have.
    pub unsafe fn old_objects(&mut self, first: Word) {
        let mut w = first;
        while w < self.objects.first {
            unsafe {
                let object = at(w);
                let words = size_of_object(self.shapes, object);
                let kind = *object as u8;
                let cells = if kind == Kind::Set as u8 || kind == Kind::Mapped as u8 || kind == Kind::Frame as u8 {
                    SLOTS..words
                } else if kind == Kind::Overlay as u8 {
                    self.root(object.add(FLAT));
                    LAYERS..words
                } else {
                    0..0
                };
                for i in cells {
                    self.root(object.add(i));
                }
                w += words.div_ceil(2) as u32;
            }
        }
    }

    /// The same for thunks. A thunk that waits was made after all that it has.
    ///
    /// The arguments of an application that is done stay behind it, two in each unit. An argument is never one of these two
    /// states, because no word is so small.
    pub unsafe fn old_thunks(&mut self, first: Word) {
        for w in first..self.thunks.first {
            unsafe {
                let thunk = at(w);
                if matches!(*thunk, state::DONE | state::DONE_CELL) {
                    self.root(thunk.add(1));
                }
            }
        }
    }
}
