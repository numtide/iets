//! Gives all words of the live objects and thunks their new values, and moves these down over the dead ones.

use super::area::Area;
use super::mark::size_of_object;
use crate::heap::views::{items_in_buffer, items_in_list, owner_of_view};
use crate::heap::{EndWords, SLOTS, at, read_pair, state};
use crate::par;
use crate::set::{COUNT, FLAT, LAYERS};
use crate::shape::Shapes;
use crate::word::*;

/// The word in a place that nothing can read any more. No value has it.
pub(crate) const DEAD: Word = 0xC000_0007;

/// The plan for all words.
pub(super) struct Slide<'v> {
    shapes: &'v Shapes,
    objects: Area,
    thunks: Area,
    root_frame: Word,
}

impl<'v> Slide<'v> {
    /// Returns the new ends, too.
    pub fn new(shapes: &'v Shapes, mut objects: Area, mut thunks: Area, root_frame: Word) -> (Slide<'v>, EndWords) {
        let ends = EndWords { objects: objects.plan(), thunks: thunks.plan() };
        (Slide { shapes, objects, thunks, root_frame }, ends)
    }

    #[inline(always)]
    pub fn is_new(&self, w: Word) -> bool {
        if is_thunk(w) { w >= self.thunks.first } else { w >= self.objects.first && is_obj(w) }
    }

    /// The new word of what is live, or `None`.
    #[inline(always)]
    pub fn new_word(&self, w: Word) -> Option<Word> {
        if !self.is_new(w) {
            return Some(w);
        }
        let area = if is_thunk(w) { &self.thunks } else { &self.objects };
        (w < area.end && area.has(w)).then(|| area.forward(w))
    }

    #[inline(always)]
    pub fn word(&self, w: Word) -> Word {
        self.new_word(w).unwrap_or(DEAD)
    }

    /// The word of a frame that code can have without a need for its slots.
    #[inline(always)]
    fn frame(&self, w: Word) -> Word {
        self.new_word(w).unwrap_or(self.root_frame)
    }

    /// Changes `count` cells.
    #[inline(always)]
    unsafe fn cells(&self, first: *mut Word, count: usize) {
        for i in 0..count {
            unsafe { *first.add(i) = self.word(*first.add(i)) };
        }
    }

    /// The new words of all objects and of all thunks.
    pub fn starts(&self) -> [Vec<Word>; 2] {
        [&self.objects, &self.thunks].map(|area| {
            let mut starts = Vec::new();
            area.each(|_, to, _| starts.push(to));
            starts
        })
    }

    /// All words get their new values before the objects move, and an object moves before the next one is read. A later one lies
    /// behind its new place.
    pub unsafe fn move_all(&self) {
        self.objects.each(|w, to, units| unsafe {
            self.object(at(w));
            copy(w, to, units);
        });
        self.thunks.each(|w, to, units| unsafe {
            self.thunk(at(w));
            copy(w, to, units);
        });
    }

    #[inline(always)]
    unsafe fn object(&self, object: *mut u32) {
        unsafe {
            let (head, second) = read_pair(object);
            let kind = head as u8;
            if kind == Kind::Set as u8 {
                self.cells(object.add(SLOTS), self.shapes.size(second) as usize);
            } else if kind == Kind::Frame as u8 {
                *object.add(1) = self.frame(second);
                self.cells(object.add(SLOTS), (head >> 8) as usize);
            } else if kind == Kind::Lambda as u8 {
                *object.add(1) = self.frame(second);
            } else if kind == Kind::List as u8 {
                let items = items_in_list(head >> 8, second);
                self.cells(object.add(items.start), items.len());
                self.owner(object);
            } else if kind == Kind::Str as u8 {
                self.owner(object);
            } else if kind == Kind::Pap as u8 {
                self.cells(object.add(1), (head >> 8) as usize + 1);
            } else if kind == Kind::Mapped as u8 {
                // The number of a literal is less than each new word, so it stays.
                self.cells(object.add(SLOTS), size_of_object(self.shapes, object) - SLOTS);
            } else if kind == Kind::Overlay as u8 {
                self.overlay(object);
            } else if kind == Kind::Buffer as u8 {
                let items = items_in_buffer(object);
                self.cells(object.add(items.start), items.len());
            }
        }
    }

    #[inline(always)]
    unsafe fn owner(&self, object: *mut u32) {
        unsafe {
            if let Some(owner) = owner_of_view(object) {
                *owner = self.word(*owner);
            }
        }
    }

    unsafe fn overlay(&self, object: *mut u32) {
        unsafe {
            self.cells(object.add(FLAT), 1);
            self.cells(object.add(LAYERS), *object.add(COUNT) as usize);
        }
    }

    #[inline(always)]
    unsafe fn thunk(&self, thunk: *mut u32) {
        unsafe {
            let (state, second) = read_pair(thunk);
            if state & 3 == state::DONE {
                *thunk.add(1) = self.word(second);
            } else if state & 3 == state::APPLY || state & state::BUSY_APPLY != 0 {
                self.cells(thunk.add(1), par::argument_count(state) as usize + 1);
            } else if state != state::FAILED {
                *thunk.add(1) = self.frame(second);
            }
        }
    }
}

#[inline(always)]
unsafe fn copy(from: Word, to: Word, units: usize) {
    if from != to {
        let (from, to) = (at(from) as *const u64, at(to) as *mut u64);
        for i in 0..units {
            unsafe { *to.add(i) = *from.add(i) };
        }
    }
}
