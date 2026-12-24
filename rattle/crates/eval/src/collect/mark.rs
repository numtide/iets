//! Finds what can be reached in the new part of the heap.
//!
//! A closure keeps only the slots that its code can read. A cell whose thunk is done becomes the value, if nobody can see the
//! difference.

use std::collections::HashSet;
use std::ops::Range;

use super::area::Area;
use super::uses::Uses;
use crate::alias::Aliases;
use crate::code::Code;
use crate::heap::views::{items_in_buffer, items_in_list, owner_of_view, size_of_buffer, size_of_list, size_of_text};
use crate::heap::{SLOTS, at, header, kind_at, read_pair, state};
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

pub(super) struct Marker<'v> {
    pub shapes: &'v Shapes,
    pub code: &'v Code,
    pub origins: &'v Origins,
    pub uses: &'v mut Uses,
    pub objects: Area,
    pub thunks: Area,
    /// The places outside of the new part that have a word of it. One can be here twice.
    pub roots: Vec<*mut Word>,
    /// Marked, but not looked at.
    open: Vec<Word>,
    /// Places with a thunk that had no mark.
    places: Vec<*mut Word>,
    /// What some code needs of a frame: a part of the groups of `Uses`, and the frame.
    closures: Vec<(Range<u32>, Word)>,
    /// The last closures, because many have the same code and the same frame.
    last: Vec<u64>,
    seen_origins: Vec<bool>,
    /// The builtins whose first argument is the number of an origin.
    pub(super) readers: [Word; 2],
    /// New frames around old ones: see `old.rs`.
    pub(super) whole_frames: HashSet<Word>,
}

fn batch(len: usize) -> Option<usize> {
    if len == 0 { None } else { Some(len.min(BATCH)) }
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

impl<'v> Marker<'v> {
    pub fn new(
        (shapes, code, origins): (&'v Shapes, &'v Code, &'v Origins),
        uses: &'v mut Uses,
        (objects, thunks): (Area, Area),
        readers: [Word; 2],
    ) -> Marker<'v> {
        Marker {
            shapes,
            code,
            origins,
            uses,
            objects,
            thunks,
            roots: Vec::new(),
            open: Vec::new(),
            places: Vec::new(),
            closures: Vec::new(),
            last: vec![0; LAST],
            seen_origins: vec![false; origins.len()],
            readers,
            whole_frames: HashSet::new(),
        }
    }

    /// Whether a word is one of the new part.
    #[inline(always)]
    pub fn is_new(&self, w: Word) -> bool {
        if is_thunk(w) { w >= self.thunks.first } else { w >= self.objects.first && is_obj(w) }
    }

    /// Whether something of the new part has a mark. Everything else is live.
    #[inline(always)]
    pub fn is_live(&self, w: Word) -> bool {
        !self.is_new(w) || if is_thunk(w) { self.thunks.has(w) } else { self.objects.has(w) }
    }

    /// Marks the word of a value or of a cell.
    #[inline(always)]
    pub fn word(&mut self, w: Word) {
        if self.is_new(w) && if is_thunk(w) { self.thunks.mark(w) } else { self.objects.mark(w) } {
            self.open.push(w);
        }
    }

    /// Marks what a place has. The place can get the value of its thunk.
    #[inline(always)]
    pub(super) unsafe fn cell(&mut self, place: *mut Word) {
        let w = unsafe { *place };
        if !is_thunk(w) {
            self.word(w);
        } else if w >= self.thunks.first && !self.thunks.has(w) {
            self.places.push(place);
        }
    }

    /// Marks what a place outside of the new part has.
    #[inline(always)]
    pub unsafe fn root(&mut self, place: *mut Word) {
        if self.is_new(unsafe { *place }) {
            self.roots.push(place);
            unsafe { self.cell(place) };
        }
    }

    /// As `root`, for a place whose thunk must stay one.
    pub unsafe fn root_word(&mut self, place: *mut Word) {
        let w = unsafe { *place };
        if self.is_new(w) {
            self.roots.push(place);
            self.word(w);
        }
    }

    /// As `root`, for the word of a frame.
    pub unsafe fn root_frame(&mut self, place: *mut Word) {
        let frame = unsafe { *place };
        if self.is_new(frame) {
            self.roots.push(place);
            unsafe { self.frame(frame) };
        }
    }

    /// Marks a frame without its slots.
    #[inline(always)]
    pub(super) unsafe fn frame(&mut self, frame: Word) {
        if self.is_new(frame) {
            self.frame_with(frame, unsafe { *at(frame) });
        }
    }

    #[inline(always)]
    fn frame_with(&mut self, frame: Word, header: u32) {
        debug_assert_eq!(header as u8, Kind::Frame as u8);
        if self.objects.mark(frame) {
            self.objects.cover(frame, (SLOTS + (header >> 8) as usize).div_ceil(2));
        }
    }

    /// The code goes on at `pc` with the frame at `place` and the operand stack below `sp`.
    pub unsafe fn code_at(&mut self, pc: u32, place: *mut Word, sp: *mut u32) {
        let open = self.uses.open_at(self.code, pc);
        unsafe {
            for i in 1..=open.height as usize {
                self.root(sp.sub(i));
            }
            self.root_frame(place);
            let mut frame = *place;
            for slots in &open.frames {
                let is_new = self.is_new(frame);
                for &slot in slots {
                    let place = at(frame).add(SLOTS + slot as usize);
                    if is_new { self.cell(place) } else { self.root(place) }
                }
                frame = self.outer(frame);
            }
            let groups = self.uses.of(self.code, open.body);
            self.used(groups, frame);
        }
    }

    /// Marks and returns the frame around a frame.
    #[inline(always)]
    unsafe fn outer(&mut self, frame: Word) -> Word {
        unsafe {
            let place = at(frame).add(1);
            if self.is_new(frame) {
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
        let mut depth = 0;
        for i in groups {
            let group = self.uses.group(i);
            unsafe {
                while depth < group.depth {
                    frame = self.outer(frame);
                    depth += 1;
                }
                let is_new = self.is_new(frame);
                if !is_new && at(frame).addr() >= CODE_START {
                    // `old.rs` marks all that an old frame has, and the frames around it are old, too.
                    return;
                }
                if group.is_large() && is_new && self.is_last(1 << 63 | (group.start as u64) << 32, frame) {
                    continue;
                }
                self.frame(frame);
                for k in 0..self.uses.slots(group).len() {
                    let place = at(frame).add(SLOTS + self.uses.slots(group)[k] as usize);
                    if is_new { self.cell(place) } else { self.root(place) }
                }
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
        if !self.is_new(frame) {
            return;
        }
        let groups = self.uses.of(self.code, b);
        if !groups.is_empty() && !self.is_last((groups.start as u64) << 32, frame) {
            self.closures.push((groups, frame));
        }
    }

    /// Goes on until nothing is left. It reads the start of several objects before it looks at them.
    pub unsafe fn finish(&mut self) {
        unsafe {
            loop {
                if let Some(n) = batch(self.closures.len()) {
                    self.finish_closures(n);
                } else if let Some(n) = batch(self.places.len()) {
                    self.finish_places(n);
                } else if let Some(n) = batch(self.open.len()) {
                    self.finish_words(n);
                } else {
                    return;
                }
            }
        }
    }

    #[inline(always)]
    unsafe fn finish_closures(&mut self, n: usize) {
        let mut near = [const { (0..0, 0, 0) }; BATCH];
        for (near, (groups, frame)) in near.iter_mut().zip(self.closures.drain(self.closures.len() - n..)) {
            *near = (groups, frame, unsafe { *at(frame) });
        }
        for (groups, frame, header) in near.into_iter().take(n) {
            self.frame_with(frame, header);
            unsafe { self.used(groups, frame) };
        }
    }

    #[inline(always)]
    unsafe fn finish_places(&mut self, n: usize) {
        let mut near = [(std::ptr::null_mut(), 0, (0, 0)); BATCH];
        for (near, place) in near.iter_mut().zip(self.places.drain(self.places.len() - n..)) {
            // The place can be there twice, so it can have a value now.
            let w = unsafe { *place };
            *near = (place, w, if is_thunk(w) { unsafe { read_pair(at(w)) } } else { (state::DONE, w) });
        }
        for &(place, w, (state, second)) in &near[..n] {
            if state == state::DONE {
                unsafe { *place = second };
                self.word(second);
            } else if self.is_new(w) && self.thunks.mark(w) {
                unsafe { self.thunk(w, state, second) };
            }
        }
    }

    #[inline(always)]
    unsafe fn finish_words(&mut self, n: usize) {
        let mut near = [(0, (0, 0)); BATCH];
        for (near, w) in near.iter_mut().zip(self.open.drain(self.open.len() - n..)) {
            *near = (w, unsafe { read_pair(at(w)) });
        }
        for &(w, (head, second)) in &near[..n] {
            unsafe { if is_thunk(w) { self.thunk(w, head, second) } else { self.object(w, head, second) } }
        }
    }

    #[inline(always)]
    unsafe fn thunk(&mut self, w: Word, state: u32, second: Word) {
        if state & 3 == state::DONE {
            self.thunks.cover(w, 1);
            self.word(second);
        } else if state & 3 == state::APPLY || state & state::BUSY_APPLY != 0 {
            unsafe { self.application(w, par::argument_count(state) as usize) };
        } else {
            self.thunks.cover(w, 1);
            if state != state::FAILED {
                self.closure(state >> 2, second);
            }
        }
    }

    unsafe fn application(&mut self, w: Word, count: usize) {
        self.thunks.cover(w, (SLOTS + count).div_ceil(2));
        unsafe {
            let words = at(w).add(1);
            if self.readers.contains(&*words) {
                self.origin(small_int(*words.add(1)) as OriginId);
            }
            for i in 0..=count {
                self.cell(words.add(i));
            }
        }
    }

    /// Marks what the aliases with live thunks need. False if there was nothing new.
    pub fn aliases(&mut self, aliases: &mut Aliases) -> bool {
        let targets = aliases.targets(|thunk| self.is_live(thunk));
        targets.into_iter().for_each(|target| self.word(target));
        !self.open.is_empty()
    }

    /// Marks the lists that a position needs.
    #[inline(always)]
    pub fn origin(&mut self, origin: OriginId) {
        if origin != 0 && !self.seen_origins[origin as usize] {
            self.new_origin(origin);
        }
    }

    #[inline(never)]
    fn new_origin(&mut self, mut origin: OriginId) {
        while origin != 0 && !std::mem::replace(&mut self.seen_origins[origin as usize], true) {
            origin = match self.origins.entry(origin) {
                OriginEntry::Pair { left, right, .. } => {
                    self.origin(right);
                    left
                }
                OriginEntry::Value(origin) => origin,
                OriginEntry::Each(list) => return self.word(list),
                _ => return,
            }
        }
    }

    #[inline(always)]
    unsafe fn object(&mut self, w: Word, head: u32, second: Word) {
        unsafe {
            let object = at(w);
            let kind = head as u8;
            if kind == Kind::Overlay as u8 && *object.add(FLAT) != 0 {
                // The other layers do not count any more.
                *object.add(COUNT) = 1;
                *object.add(LAYERS) = *object.add(FLAT);
            }
            let words = size_of_object(self.shapes, object);
            if kind == Kind::Mapped as u8 {
                self.origin(head >> 8);
                return self.mapped(w, words);
            }
            self.objects.cover(w, words.div_ceil(2));
            let cells = if kind == Kind::Set as u8 {
                self.origin(head >> 8);
                SLOTS..words
            } else if kind == Kind::List as u8 {
                self.owner(object);
                items_in_list(head >> 8, second)
            } else if kind == Kind::Lambda as u8 {
                return self.closure(head >> 8, second);
            } else if kind == Kind::Pap as u8 {
                1..words
            } else if kind == Kind::Overlay as u8 {
                self.origin(head >> 8);
                LAYERS..words
            } else if kind == Kind::Str as u8 {
                return self.owner(object);
            } else if kind == Kind::Buffer as u8 {
                items_in_buffer(object)
            } else {
                debug_assert!(kind != Kind::Frame as u8);
                return;
            };
            for i in cells {
                self.cell(object.add(i));
            }
        }
    }

    /// Marks what has the content of a text or of a list, if it is a view.
    #[inline(always)]
    unsafe fn owner(&mut self, object: *mut u32) {
        unsafe {
            if let Some(owner) = owner_of_view(object) {
                self.word(*owner);
            }
        }
    }

    /// A set whose cells are made when somebody reads them. Without a hole, it is a plain set from now on.
    unsafe fn mapped(&mut self, w: Word, words: usize) {
        unsafe {
            let object = at(w);
            let (mut has_holes, end) = (false, words - 2);
            for i in SLOTS..end {
                if *object.add(i) == HOLE { has_holes = true } else { self.cell(object.add(i)) }
            }
            if !has_holes {
                *object = header(Kind::Set, *object >> 8);
                return self.objects.cover(w, end.div_ceil(2));
            }
            self.objects.cover(w, words.div_ceil(2));
            let (f, source) = (*object.add(end), *object.add(end + 1));
            if is_obj(f) && kind_at(at(f)) == Kind::Frame as u32 {
                self.frame(f);
                let groups = self.uses.of_literal(self.code, source);
                self.used(groups, f);
            } else {
                self.word(f);
                self.word(source);
            }
        }
    }
}
