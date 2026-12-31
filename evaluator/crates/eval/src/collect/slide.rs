//! Gives all words of the live objects and thunks their new values, and moves these down over the dead ones.

use super::area::{Area, Region};
use super::cut::Moves;
use super::mark::{size_of_object, units_of_application};
use super::team::{Crew, Done};
use crate::heap::views::{items_in_buffer, items_in_list, owner_of_view};
use crate::heap::{EndWords, SLOTS, at, read_pair, state};
use crate::par;
use crate::set::{COUNT, FLAT, LAYERS};
use crate::shape::Shapes;
use crate::word::*;

/// The word in a place that nothing can read any more. No value has it.
pub(crate) const DEAD: Word = 0xC000_0007;

/// The plan for all words.
pub(super) struct Slide {
    objects: Area,
    thunks: Area,
    object_regions: Vec<Region>,
    thunk_regions: Vec<Region>,
    root_frame: Word,
    /// The owners of views that are smaller now. No other word of them is live.
    moves: Moves,
}

struct Unchanged<'v>(&'v Shapes);

// SAFETY: the evaluator does not run, so nobody changes a table.
unsafe impl Sync for Unchanged<'_> {}

impl Unchanged<'_> {
    #[inline(always)]
    fn shapes(&self) -> &Shapes {
        self.0
    }
}

fn plan(area: &Area, crew: Crew) -> (Vec<Region>, Word) {
    let counts = crew.collect(area.regions(), |region| area.count(region));
    let (regions, end) = area.plan(&counts);
    crew.each(area.regions(), |region| area.number(&regions, region));
    (regions, end)
}

impl Slide {
    /// Returns the new ends, too.
    pub fn new((objects, thunks): (Area, Area), moves: Moves, root_frame: Word, crew: Crew) -> (Slide, EndWords) {
        let (object_regions, objects_end) = plan(&objects, crew);
        let (thunk_regions, thunks_end) = plan(&thunks, crew);
        let ends = EndWords { objects: objects_end, thunks: thunks_end };
        (Slide { objects, thunks, object_regions, thunk_regions, root_frame, moves }, ends)
    }

    #[inline(always)]
    pub fn is_new(&self, w: Word) -> bool {
        if is_thunk(w) { w >= self.thunks.first } else { w >= self.objects.first && is_obj(w) }
    }

    /// The new word of what is live, or `None`.
    pub fn new_word(&self, w: Word) -> Option<Word> {
        let word = self.word(w);
        (word != DEAD && !self.moves.contains_key(&w)).then_some(word)
    }

    /// The same for a cell, or `DEAD`.
    #[inline(always)]
    pub fn word(&self, w: Word) -> Word {
        if !self.is_new(w) {
            return w;
        }
        let area = if is_thunk(w) { &self.thunks } else { &self.objects };
        area.new_word(w).unwrap_or(DEAD)
    }

    /// Where the first live object or thunk from this place on is now.
    pub fn new_place(&self, w: Word, ends: EndWords) -> Word {
        if is_thunk(w) { self.thunks.new_place(w, ends.thunks) } else { self.objects.new_place(w, ends.objects) }
    }

    /// The word of a frame that code can have without a need for its slots.
    #[inline(always)]
    fn frame(&self, w: Word) -> Word {
        let word = self.word(w);
        if word == DEAD { self.root_frame } else { word }
    }

    /// Changes `count` cells.
    #[inline(always)]
    unsafe fn cells(&self, first: *mut Word, count: usize) {
        for i in 0..count {
            unsafe { *first.add(i) = self.word(*first.add(i)) };
        }
    }

    /// Before the move: the new words of all objects and of all thunks.
    pub fn starts(&self, shapes: &Shapes) -> [Vec<Word>; 2] {
        let mut starts = [Vec::new(), Vec::new()];
        for region in 0..self.objects.regions() {
            self.objects.each(&self.object_regions, region, |w, to| unsafe {
                starts[0].push(to);
                size_of_object(shapes, at(w)).div_ceil(2)
            });
        }
        for region in 0..self.thunks.regions() {
            self.thunks.each(&self.thunk_regions, region, |w, to| unsafe {
                starts[1].push(to);
                units_of_thunk(*at(w))
            });
        }
        starts
    }

    /// Some new places where an object starts, in order.
    pub fn borders(&self) -> impl Iterator<Item = Word> {
        self.object_regions.iter().map(|region| self.objects.first + region.to.start as u32)
    }

    /// Gives all words their new values, and moves the objects and the thunks.
    pub unsafe fn move_all(&self, shapes: &Shapes, crew: Crew) {
        let table = Unchanged(shapes);
        move_area(&self.objects, &self.object_regions, crew, |w| unsafe {
            self.object(table.shapes(), at(w)).div_ceil(2)
        });
        move_area(&self.thunks, &self.thunk_regions, crew, |w| unsafe { self.thunk(at(w)) });
    }

    /// Returns the number of words.
    #[inline(always)]
    unsafe fn object(&self, shapes: &Shapes, object: *mut u32) -> usize {
        unsafe {
            let (head, second) = read_pair(object);
            let kind = head as u8;
            if kind == Kind::Set as u8 {
                let size = shapes.size(second) as usize;
                self.cells(object.add(SLOTS), size);
                return SLOTS + size;
            } else if kind == Kind::Frame as u8 {
                *object.add(1) = self.frame(second);
                self.cells(object.add(SLOTS), (head >> 8) as usize);
                return SLOTS + (head >> 8) as usize;
            } else if kind == Kind::Lambda as u8 {
                *object.add(1) = self.frame(second);
                return 2;
            }
            let size = size_of_object(shapes, object);
            if kind == Kind::List as u8 {
                let items = items_in_list(head >> 8, second);
                self.cells(object.add(items.start), items.len());
                self.owner(object);
            } else if kind == Kind::Str as u8 {
                self.owner(object);
            } else if kind == Kind::Pap as u8 {
                self.cells(object.add(1), size - 1);
            } else if kind == Kind::Mapped as u8 {
                // The number of a literal is less than each new word, so it stays.
                self.cells(object.add(SLOTS), size - SLOTS);
            } else if kind == Kind::Overlay as u8 {
                self.overlay(object);
            } else if kind == Kind::Buffer as u8 {
                let items = items_in_buffer(object);
                self.cells(object.add(items.start), items.len());
            }
            size
        }
    }

    #[inline(always)]
    unsafe fn owner(&self, object: *mut u32) {
        unsafe {
            let Some(place) = owner_of_view(object) else { return };
            let owner = *place;
            if !self.is_new(owner) {
                return;
            }
            let start = self.moves.get(&owner).copied().unwrap_or(0);
            *place = self.word(owner + start);
            // A text counts bytes, and a list words.
            *place.add(1) -= start * if *object as u8 == Kind::Str as u8 { 8 } else { 2 };
        }
    }

    unsafe fn overlay(&self, object: *mut u32) {
        unsafe {
            self.cells(object.add(FLAT), 1);
            self.cells(object.add(LAYERS), *object.add(COUNT) as usize);
        }
    }

    /// Returns the number of units.
    #[inline(always)]
    unsafe fn thunk(&self, thunk: *mut u32) -> usize {
        unsafe {
            let (state, second) = read_pair(thunk);
            if state & 3 == state::DONE {
                *thunk.add(1) = self.word(second);
            } else if state & 3 == state::APPLY || state & state::BUSY_APPLY != 0 {
                self.cells(thunk.add(1), par::argument_count(state) as usize + 1);
            } else if state != state::FAILED {
                *thunk.add(1) = self.frame(second);
            }
            units_of_thunk(state)
        }
    }
}

#[inline(always)]
fn units_of_thunk(state: u32) -> usize {
    if state & 3 != state::DONE && (state & 3 == state::APPLY || state & state::BUSY_APPLY != 0) {
        units_of_application(par::argument_count(state) as usize)
    } else {
        1
    }
}

/// `change` gives the words of an object or a thunk their new values, and returns its units.
///
/// All that is in a region gets its new words first. Then it moves, when the regions are done that it moves over. A later one
/// can only move over it after that.
fn move_area(area: &Area, regions: &[Region], crew: Crew, change: impl Fn(Word) -> usize + Sync) {
    let done = Done::new(if crew.count > 1 { regions.len() } else { 0 });
    crew.each(regions.len(), |region| {
        area.each(regions, region, |w, _| change(w));
        if crew.count > 1 {
            let needed = area.regions_before(regions, region);
            par::wait_until(|| done.is_done(needed));
        }
        area.runs(regions, region, |from, to, units| unsafe { copy(from, to, units) });
        if crew.count > 1 {
            done.end(region);
        }
    });
}

#[inline(always)]
unsafe fn copy(from: Word, to: Word, units: usize) {
    /// A call costs more for less.
    const FEW: usize = 32;
    let (from, to) = (at(from) as *const u64, at(to) as *mut u64);
    if units > FEW {
        return unsafe { std::ptr::copy(from, to, units) };
    }
    for i in 0..units {
        unsafe { *to.add(i) = *from.add(i) };
    }
}
