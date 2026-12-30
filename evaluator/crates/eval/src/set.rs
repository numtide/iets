//! Sets. A set has one of three forms:
//!
//! - `Set`: a shape and its slots.
//! - `Mapped`: the result of `mapAttrs`, or a large literal. A slot is `HOLE` until somebody reads it.
//! - `Overlay`: `a // b` of large sets. It has the two sides as layers. Its names and its slots are only made if somebody
//!   needs all of them.
//!
//! All functions take a value word that is a set, if they do not say something else.

use std::mem::MaybeUninit;

use crate::code::{Lit, op};
use crate::error::Failed;
use crate::heap::{SLOTS, at, copy_words, header, kind_at, word_of, write_pair};
use crate::par;
use crate::shape::{PlanId, Run};
use crate::table::pair;
use crate::vm::Vm;
use crate::word::*;

/// `UPDL` and `LUPD` take a literal with up to this many names.
pub(crate) const SMALL_LITERAL: u32 = 64;
/// `a // b` with this many names or more makes an overlay.
const OVERLAY_NAMES: u32 = 256;
/// The shape word of an overlay whose names nobody needed yet.
/// It is not `u32::MAX`: a pair with that number looks like a free place of a `NumberMap`.
const NO_SHAPE: u32 = 0xFFFF_FFFE;
/// A search goes through all layers. One layer more, and two neighbours become one.
const MAX_LAYERS: usize = 32;

// The words of an overlay.
/// One layer with all names, or 0. The other layers do not count then.
pub(crate) const FLAT: usize = 2;
/// The number of names, or more.
const BOUND: usize = 3;
pub(crate) const COUNT: usize = 4;
/// Each layer is a `Set` or a `Mapped`. A later one wins.
pub(crate) const LAYERS: usize = 5;

#[derive(Clone, Copy)]
pub(crate) struct Found {
    pub overlay: Word,
    name: Sym,
    /// A set that is no overlay, or `ERR` if the name is absent.
    leaf: Word,
    slot: u32,
}

/// The fields of `Vm` for this module. See `team::Caches`.
#[derive(Default)]
pub struct SetState {
    /// Empty lists with room.
    names: Vec<Sym>,
    runs: Vec<Run>,
}

/// A name that a literal adds to its set.
#[derive(Clone, Copy)]
pub(crate) struct NewName {
    pub name: Sym,
    pub cell: Word,
    pub origin: OriginId,
}

const FOUND: usize = 4096;

pub(crate) fn no_searches() -> Vec<Found> {
    vec![Found { overlay: 0, name: 0, leaf: ERR, slot: 0 }; FOUND]
}

#[inline(always)]
fn found_at(overlay: Word, name: Sym) -> usize {
    let mixed = (overlay as usize).wrapping_mul(0x9E37_79B1) ^ (name as usize).wrapping_mul(0x85EB_CA77);
    (mixed >> 8) % FOUND
}

/// The cells of a set, in the order of its shape.
pub(crate) struct Cells {
    start: *const Word,
    count: u32,
}

impl Cells {
    #[inline(always)]
    pub fn at(&self, i: u32) -> Word {
        assert!(i < self.count);
        // SAFETY: an object has its place until the end of the program.
        unsafe { par::read(self.start.add(i as usize)) }
    }
}

impl Vm {
    #[inline(always)]
    pub fn is_set(&self, w: Word) -> bool {
        const SETS: u32 = 1 << Kind::Set as u32 | 1 << Kind::Mapped as u32 | 1 << Kind::Overlay as u32;
        if is_obj(w) { SETS.wrapping_shr(unsafe { kind_at(self.heap.object(w)) }) & 1 != 0 } else { w == EMPTY_SET }
    }

    pub fn origin_of(&self, s: Word) -> OriginId {
        if s == EMPTY_SET { 0 } else { unsafe { *self.heap.object(s) >> 8 } }
    }

    #[inline(always)]
    fn is_overlay(&self, s: Word) -> bool {
        self.heap.is_kind(s, Kind::Overlay)
    }

    /// The shape word of a set that is not empty. It can be `NO_SHAPE`, and then another thread can write it now.
    #[inline(always)]
    pub(crate) fn shape_word(&self, s: Word) -> u32 {
        unsafe { par::read(self.heap.object(s).add(1)) }
    }

    /// The layers of a set that is not empty. One that is no overlay is its own only layer.
    fn layers<'s>(&'s self, s: &'s Word) -> &'s [Word] {
        if !self.is_overlay(*s) {
            return std::slice::from_ref(s);
        }
        unsafe {
            let object = at(*s);
            if par::read(object.add(FLAT)) != 0 {
                return std::slice::from_raw_parts(object.add(FLAT), 1);
            }
            std::slice::from_raw_parts(object.add(LAYERS), *object.add(COUNT) as usize)
        }
    }

    /// The names. For an overlay, this merges the names of both sides.
    #[inline(always)]
    pub fn shape_of(&mut self, s: Word) -> ShapeId {
        if s == EMPTY_SET {
            return crate::shape::EMPTY;
        }
        let shape = self.shape_word(s);
        if shape == NO_SHAPE { self.overlay_shape(s) } else { shape }
    }

    /// The number of names.
    pub fn set_size(&mut self, s: Word) -> u32 {
        let shape = self.shape_of(s);
        self.shapes.size(shape)
    }

    /// The cell word of a name.
    #[inline]
    pub fn get(&mut self, s: Word, y: Sym) -> Option<Word> {
        if s == EMPTY_SET {
            return None;
        }
        if self.is_overlay(s) {
            return self.overlay_get(s, y);
        }
        let slot = self.shapes.find(self.shape_word(s), y)?;
        Some(unsafe { self.read_slot(s, slot) })
    }

    /// `get` for a name that this program looks for in many sets with few shapes, such as `outPath`.
    #[inline]
    pub(crate) fn get_known(&mut self, s: Word, y: Sym) -> Option<Word> {
        if s == EMPTY_SET {
            return None;
        }
        if self.is_overlay(s) {
            return self.overlay_get(s, y);
        }
        let slot = self.shapes.find_known(self.shape_word(s), y)?;
        Some(unsafe { self.read_slot(s, slot) })
    }

    /// The cell word at an index of the shape.
    pub fn slot(&mut self, s: Word, i: u32) -> Word {
        let shape = self.shape_of(s);
        assert!(i < self.shapes.size(shape));
        if self.is_overlay(s) { self.overlay_slot(s, i) } else { unsafe { self.read_slot(s, i) } }
    }

    #[inline(never)]
    fn overlay_slot(&mut self, s: Word, i: u32) -> Word {
        if let [flat] = *self.layers(&s) {
            return unsafe { self.read_slot(flat, i) };
        }
        let name = self.shapes.names(self.shape_word(s))[i as usize];
        self.overlay_get(s, name).expect("a name of the shape")
    }

    /// The k-th name in byte order, and its cell. `shape` is `shape_of(s)`.
    #[inline(always)]
    pub fn nth_by_name(&mut self, s: Word, shape: ShapeId, k: u32) -> (Sym, Word) {
        self.shapes.order(shape, &self.syms);
        let (name, slot) = self.shapes.nth_by_name(shape, k);
        assert_eq!(shape, self.shape_word(s));
        (name, if self.is_overlay(s) { self.overlay_slot(s, slot) } else { unsafe { self.read_slot(s, slot) } })
    }

    /// All cells in the order of the shape. This fills a mapped set and makes an overlay flat.
    pub fn slots(&mut self, s: Word) -> &[Word] {
        if s == EMPTY_SET {
            return &[];
        }
        unsafe {
            let slots = self.all_slots(s);
            let n = self.shapes.size(self.shape_word(s));
            std::slice::from_raw_parts(slots, n as usize)
        }
    }

    #[inline(always)]
    unsafe fn read_slot(&mut self, s: Word, i: u32) -> Word {
        unsafe {
            debug_assert!(!self.is_overlay(s) && i < self.shapes.size(self.shape_word(s)));
            let cell = par::read(at(s).add(SLOTS + i as usize));
            if cell == HOLE { self.fill_hole(s, i) } else { cell }
        }
    }

    /// All cells. This fills a mapped set and makes an overlay flat.
    pub(crate) fn cells(&mut self, s: Word) -> Cells {
        let count = self.set_size(s);
        Cells { start: if count == 0 { std::ptr::null() } else { unsafe { self.all_slots(s) } }, count }
    }

    /// `s` is not empty.
    #[inline(always)]
    pub(crate) unsafe fn all_slots(&mut self, s: Word) -> *const Word {
        unsafe {
            if kind_at(self.heap.object(s)) == Kind::Set as u32 {
                return at(s).add(SLOTS);
            }
            self.fill_all(s)
        }
    }

    #[inline(never)]
    unsafe fn fill_all(&mut self, s: Word) -> *const Word {
        unsafe {
            if self.is_overlay(s) {
                let flat = self.flatten(s);
                return self.all_slots(flat);
            }
            let slots = at(s).add(SLOTS);
            let shape = self.shapes.shape(self.shape_word(s));
            let (names, n) = (shape.names, shape.n as usize);
            let (f, source) = (*slots.add(n), *slots.add(n + 1));
            if self.heap.is_kind(f, Kind::Frame) {
                for i in 0..n {
                    if par::read(slots.add(i)) == HOLE {
                        let cell = self.literal_cell(source, f, i);
                        par::fill(slots.add(i), cell);
                    }
                }
                return slots;
            }
            let values = self.all_slots(source);
            for i in 0..n {
                if par::read(slots.add(i)) == HOLE {
                    // The value is there, but ThreadSanitizer takes the exchange of a thread that came too late for a write.
                    let value = par::read(values.add(i));
                    let cell = self.heap.app(f, &[sym_word(*names.add(i)), value]);
                    par::fill(slots.add(i), cell);
                }
            }
            slots
        }
    }

    /// The cell of a large literal at a slot.
    #[inline(always)]
    unsafe fn literal_cell(&mut self, literal: LitId, frame: Word, i: usize) -> Word {
        let first = self.code.lits.get(literal).desc;
        unsafe { self.build::<true>(self.code.descs.get(first + i as u32), at(frame)).0 }
    }

    /// Makes a cell of a set of the kind `Mapped`: `f name value`, or what the literal has there.
    #[inline(never)]
    unsafe fn fill_hole(&mut self, s: Word, i: u32) -> Word {
        unsafe {
            let object = at(s);
            let shape = *object.add(1);
            let after = object.add(SLOTS + self.shapes.size(shape) as usize);
            let (f, source) = (*after, *after.add(1));
            let cell = if self.heap.is_kind(f, Kind::Frame) {
                self.literal_cell(source, f, i as usize)
            } else {
                let name = self.shapes.names(shape)[i as usize];
                let value = self.slot(source, i);
                self.heap.app(f, &[sym_word(name), value])
            };
            par::fill(object.add(SLOTS + i as usize), cell)
        }
    }

    /// Room for a set with at least one name. The caller fills all slots before it does anything else.
    #[inline(always)]
    pub(crate) fn alloc_set(&mut self, shape: ShapeId, n: usize, o: OriginId) -> *mut u32 {
        crate::count!(self.heap.counts.sets);
        let object = self.heap.alloc(SLOTS + n);
        unsafe { write_pair(object, header(Kind::Set, o), shape) };
        object
    }

    /// `fill` writes all slots, in the order of the shape. It cannot allocate, because the heap is borrowed.
    pub fn new_set(&mut self, shape: ShapeId, o: OriginId, fill: impl FnOnce(&mut [Word])) -> Word {
        let n = self.shapes.size(shape) as usize;
        if n == 0 {
            return EMPTY_SET;
        }
        let object = self.alloc_set(shape, n, o);
        fill(unsafe { std::slice::from_raw_parts_mut(object.add(SLOTS), n) });
        word_of(object)
    }

    /// `entries` does not have a name twice.
    pub fn set_of(&mut self, entries: &mut [(Sym, Word)], o: OriginId) -> Word {
        // One comparison of 64 bits is cheaper than two.
        entries.sort_unstable_by_key(|&(name, cell)| pair(name, cell));
        self.set_from(entries, o)
    }

    /// `sorted` is in the order of symbol numbers, without double names.
    pub fn set_from(&mut self, sorted: &[(Sym, Word)], o: OriginId) -> Word {
        self.sets.names.clear();
        self.sets.names.extend(sorted.iter().map(|entry| entry.0));
        let shape = self.shapes.intern(&self.sets.names);
        self.look_soon();
        self.new_set(shape, o, |slots| {
            for (slot, entry) in slots.iter_mut().zip(sorted) {
                *slot = entry.1;
            }
        })
    }

    /// The set with one name.
    pub fn single(&mut self, y: Sym, cell: Word, o: OriginId) -> Word {
        let shape = self.shapes.intern(&[y]);
        self.new_set(shape, o, |slots| slots[0] = cell)
    }

    /// The set with these names, which it does not have. They are in the order of the source, and there is at least one.
    pub(crate) fn with_names(&mut self, set: Word, new: &mut [NewName]) -> Word {
        let is_empty = set == EMPTY_SET || self.shape_word(set) == crate::shape::EMPTY;
        if let &mut [new] = new
            && is_empty
        {
            return self.single(new.name, new.cell, new.origin);
        }
        // Such a set gets a layer for them.
        let is_large = !is_empty && self.bound(set) + new.len() as u32 >= OVERLAY_NAMES;
        let old = if is_empty || is_large { EMPTY_SET } else { set };
        let mut origin = self.origin_of(old);
        for (i, new) in new.iter().enumerate() {
            let is_first = old == EMPTY_SET && i == 0;
            origin = if is_first { new.origin } else { self.origins.with_name(origin, new.origin, new.name) };
        }
        new.sort_unstable_by_key(|new| new.name);
        let old_shape = self.shape_of(old);
        let mut cells = if old == EMPTY_SET { std::ptr::null() } else { unsafe { self.all_slots(old) } };
        let mut names = std::mem::take(&mut self.sets.names);
        names.clear();
        let mut rest = self.shapes.names(old_shape);
        for new in &*new {
            let (before, after) = rest.split_at(rest.partition_point(|&name| name < new.name));
            names.extend_from_slice(before);
            names.push(new.name);
            rest = after;
        }
        names.extend_from_slice(rest);
        let shape = self.shapes.intern(&names);
        self.look_soon();
        let mut new = new.iter().peekable();
        let made = self.new_set(shape, origin, |slots| {
            for (slot, &name) in slots.iter_mut().zip(&names) {
                *slot = match new.next_if(|new| new.name == name) {
                    Some(new) => new.cell,
                    // SAFETY: the old set has a slot for each other name.
                    None => unsafe {
                        let cell = par::read(cells);
                        cells = cells.add(1);
                        cell
                    },
                };
            }
        });
        self.sets.names = names;
        if is_large { self.update(set, made) } else { made }
    }

    /// Changes a cell of a set that nobody has seen yet.
    pub(crate) fn fill_slot(&mut self, s: Word, name: Sym, cell: Word) {
        assert!(self.heap.is_kind(s, Kind::Set));
        let slot = self.shapes.find(self.shape_word(s), name).expect("a name of the set");
        unsafe { *at(s).add(SLOTS + slot as usize) = cell };
    }

    /// A set without names. A printer for errors and traces shows that it is not the one that all `{ }` share. Nix makes it
    /// where it has room for names that did not come.
    pub(crate) fn new_empty_set(&mut self) -> Word {
        word_of(self.alloc_set(crate::shape::EMPTY, 0, 0))
    }

    /// The names in byte order, as a list of strings.
    pub fn names_by_name(&mut self, s: Word) -> Word {
        let shape = self.shape_of(s);
        let n = self.shapes.size(shape) as usize;
        self.shapes.order(shape, &self.syms);
        let (names, order) = self.shapes.ordered(shape);
        self.heap.list_of(n, |_, i| sym_word(names[order[i] as usize]))
    }

    /// The cells in the byte order of their names, as a list.
    pub fn values_by_name(&mut self, s: Word) -> Word {
        let shape = self.shape_of(s);
        let n = self.shapes.size(shape) as usize;
        if n == 0 {
            return EMPTY_LIST;
        }
        self.shapes.order(shape, &self.syms);
        unsafe {
            let slots = self.all_slots(s);
            let (_, order) = self.shapes.ordered(shape);
            self.heap.list_of(n, |_, i| par::read(slots.add(order[i] as usize)))
        }
    }

    /// The set of the names at some indexes of the shape, which are in ascending order.
    pub fn selected(&mut self, s: Word, slots: &[u32], o: OriginId) -> Word {
        if slots.is_empty() {
            return if self.set_size(s) == 0 { EMPTY_SET } else { self.new_empty_set() };
        }
        let shape = self.shape_of(s);
        let names = self.shapes.names(shape);
        let names: Vec<Sym> = slots.iter().map(|&slot| names[slot as usize]).collect();
        let shape = self.shapes.intern(&names);
        self.look_soon();
        let few = slots.len() * 4 < self.set_size(s) as usize;
        unsafe {
            if few {
                // Do not fill all of a mapped set for some names.
                let cells: Vec<Word> = slots.iter().map(|&slot| self.slot(s, slot)).collect();
                return self.new_set(shape, o, |to| to.copy_from_slice(&cells));
            }
            let from = self.all_slots(s);
            self.new_set(shape, o, |to| {
                for (to, &slot) in to.iter_mut().zip(slots) {
                    *to = *from.add(slot as usize);
                }
            })
        }
    }

    /// `removeAttrs s list`, if `without` had this shape and this list before.
    #[inline]
    pub fn without_again(&mut self, s: Word, list: Word) -> Option<Word> {
        let from = self.shape_of(s);
        let plan = self.shapes.known_removal(from, list)?;
        let shape = self.shapes.plan(plan).0;
        Some(self.part(s, shape, |vm| vm.shapes.plan(plan).1))
    }

    /// The set without the names at some slots, which are in ascending order. They are those of a list.
    pub fn without(&mut self, s: Word, list: Word, removed: &[u32]) -> Word {
        let from = self.shape_of(s);
        let size = self.shapes.size(from);
        if size > Run::MAX_NAMES || (size - removed.len() as u32) * 4 < size {
            let mut next = removed.iter().copied().peekable();
            let kept: Vec<u32> = (0..size).filter(|&slot| next.next_if_eq(&slot).is_none()).collect();
            return self.selected(s, &kept, self.origin_of(s));
        }
        let (mut names, mut runs) = (std::mem::take(&mut self.sets.names), std::mem::take(&mut self.sets.runs));
        let shape = self.shapes.without(from, removed, &mut names, &mut runs);
        self.shapes.keep_removal(from, list, shape, &runs);
        self.look_soon();
        let made = self.part(s, shape, |_| &runs);
        (self.sets.names, self.sets.runs) = (names, runs);
        made
    }

    /// The set with the slots of `s` in some runs, which have the names of `shape`.
    #[inline(always)]
    fn part<'r>(&'r mut self, s: Word, shape: ShapeId, runs: impl FnOnce(&'r Vm) -> &'r [Run]) -> Word {
        let size = self.shapes.size(shape) as usize;
        if size == 0 {
            return self.selected(s, &[], 0);
        }
        unsafe {
            let from = self.all_slots(s);
            let object = self.alloc_set(shape, size, self.origin_of(s));
            copy_runs(runs(self), from, from, object.add(SLOTS));
            word_of(object)
        }
    }

    /// `mapAttrs f s`. It forces nothing.
    pub fn mapped(&mut self, f: Word, s: Word) -> Word {
        let shape = self.shape_of(s);
        if shape == crate::shape::EMPTY { EMPTY_SET } else { self.with_holes(shape, 0, f, s) }
    }

    /// The set of a large literal. `frame` is in the heap.
    #[inline(never)]
    pub(crate) fn large_literal(&mut self, literal: LitId, frame: Word) -> Word {
        let lit = self.code.lits.get(literal);
        self.with_holes(lit.shape, lit.origin, frame, literal)
    }

    #[inline(always)]
    fn with_holes(&mut self, shape: ShapeId, origin: OriginId, f: Word, source: Word) -> Word {
        let n = self.shapes.size(shape) as usize;
        let object = self.heap.alloc(SLOTS + n + 2);
        unsafe {
            write_pair(object, header(Kind::Mapped, origin), shape);
            for i in 0..n {
                *object.add(SLOTS + i) = HOLE;
            }
            *object.add(SLOTS + n) = f;
            *object.add(SLOTS + n + 1) = source;
        }
        word_of(object)
    }

    /// `a // b`.
    pub fn update(&mut self, a: Word, b: Word) -> Word {
        crate::count!(self.heap.counts.updates);
        if a == EMPTY_SET {
            return b;
        }
        if b == EMPTY_SET {
            return if self.shape_word(a) == crate::shape::EMPTY { b } else { a };
        }
        unsafe {
            // Sets that make an overlay have no plan.
            match self.shapes.known_plan(self.shape_word(a), self.shape_word(b)) {
                Some(plan) => self.update_by_plan(plan, a, b),
                None => self.update_first(a, b),
            }
        }
    }

    /// Does an `UPDL` or a `LUPD`, whose first word is `word`. `frame` can move.
    #[inline(never)]
    pub(crate) unsafe fn update_literal<const MANY: bool>(
        &mut self,
        set: Word,
        word: u32,
        mut frame: *mut u32,
    ) -> (Word, *mut u32) {
        let lit = self.code.lits.get(word >> 8);
        // The copies read 8 cells at once.
        let mut cells = [const { MaybeUninit::<Word>::uninit() }; SMALL_LITERAL as usize + 8];
        for (i, cell) in cells[..lit.n as usize].iter_mut().enumerate() {
            let descriptor = self.code.descs.get(lit.desc + i as u32);
            let (value, moved) = unsafe { self.build::<MANY>(descriptor, frame) };
            cell.write(value);
            frame = moved;
        }
        (unsafe { self.update_with(set, lit, cells.as_ptr().cast(), word & 0xFF == op::UPDL) }, frame)
    }

    /// `//` of a set and a literal with these cells. The literal is the right side if `is_right` holds.
    #[inline(always)]
    unsafe fn update_with(&mut self, set: Word, lit: Lit, cells: *const Word, is_right: bool) -> Word {
        unsafe {
            if set != EMPTY_SET {
                let shape = self.shape_word(set);
                let (left, right) = if is_right { (shape, lit.shape) } else { (lit.shape, shape) };
                if let Some(plan) = self.shapes.known_plan(left, right) {
                    let (origin, slots) = (self.origin_of(set), self.all_slots(set));
                    let (origins, sides) = if is_right {
                        ((origin, lit.origin), (slots, cells))
                    } else {
                        ((lit.origin, origin), (cells, slots))
                    };
                    let origin = self.update_origin(plan, origins, right);
                    return self.planned_set(plan, origin, sides);
                }
            }
            let object = self.alloc_set(lit.shape, lit.n as usize, lit.origin);
            copy_words(cells, object.add(SLOTS), lit.n as usize);
            let literal = word_of(object);
            if is_right { self.update(set, literal) } else { self.update(literal, set) }
        }
    }

    pub(crate) fn has_few_plans(&self) -> bool {
        self.options.collect_stress == 0 && self.shapes.has_few_plans(self.heap.bytes())
    }

    #[inline(never)]
    unsafe fn update_first(&mut self, a: Word, b: Word) -> Word {
        // They can come from `new_empty_set`.
        for (one, other) in [(a, b), (b, a)] {
            if self.shape_word(one) == crate::shape::EMPTY {
                return other;
            }
        }
        unsafe {
            if self.bound(a) + self.bound(b) >= OVERLAY_NAMES {
                return self.overlay(a, b);
            }
            let (left, right) = (self.shape_of(a), self.shape_of(b));
            if let Some(plan) = self.shapes.known_plan(left, right) {
                return self.update_by_plan(plan, a, b);
            }
            let mut runs = std::mem::take(&mut self.sets.runs);
            let shape = self.shapes.merge((left, right), self.has_few_plans(), &mut runs);
            self.look_soon();
            let (from_a, from_b) = (self.origin_of(a), self.origin_of(b));
            let origin = if from_a | from_b == 0 { 0 } else { self.origins.pair(from_a, from_b, right) };
            let (a, b) = (self.all_slots(a), self.all_slots(b));
            let object = self.alloc_set(shape, self.shapes.size(shape) as usize, origin);
            copy_runs(&runs, a, b, object.add(SLOTS));
            self.sets.runs = runs;
            word_of(object)
        }
    }

    /// Neither side is empty.
    #[inline(always)]
    unsafe fn update_by_plan(&mut self, plan: PlanId, a: Word, b: Word) -> Word {
        unsafe {
            let origins = (self.origin_of(a), self.origin_of(b));
            let origin = self.update_origin(plan, origins, self.shape_word(b));
            let sides = (self.all_slots(a), self.all_slots(b));
            self.planned_set(plan, origin, sides)
        }
    }

    /// `left` and `right` are the slots of both sides.
    #[inline(always)]
    unsafe fn planned_set(
        &mut self,
        plan: PlanId,
        origin: OriginId,
        (left, right): (*const Word, *const Word),
    ) -> Word {
        unsafe {
            let (shape, n) = {
                let plan = self.shapes.whole_plan(plan);
                (plan.shape, plan.size as usize)
            };
            let object = self.alloc_set(shape, n, origin);
            copy_runs(self.shapes.whole_plan(plan).runs(), left, right, object.add(SLOTS));
            word_of(object)
        }
    }

    /// The same two literals meet again and again, so a plan keeps the last answer. `shape` is that of the right side.
    #[inline(always)]
    fn update_origin(&mut self, plan: PlanId, (left, right): (OriginId, OriginId), shape: ShapeId) -> OriginId {
        if left | right == 0 {
            return 0;
        }
        let last = self.shapes.last_origins(plan);
        if (last.0, last.1) == (left, right) {
            return last.2;
        }
        let origin = self.origins.pair(left, right, shape);
        self.shapes.keep_origins(plan, (left, right, origin));
        origin
    }

    /// The number of names of a set that is not empty, or more.
    fn bound(&self, s: Word) -> u32 {
        if self.is_overlay(s) { unsafe { par::read(at(s).add(BOUND)) } } else { self.shapes.size(self.shape_word(s)) }
    }

    /// See `ahead.rs`.
    #[inline(always)]
    pub(crate) fn ask_names_of(&mut self, s: Word) -> Result<(), Failed> {
        if self.is_helper() && s != EMPTY_SET { self.ask_names(self.bound(s)) } else { Ok(()) }
    }

    /// `a // b` for large sets.
    #[inline(never)]
    unsafe fn overlay(&mut self, a: Word, b: Word) -> Word {
        if self.ask_names_of(a).is_err() || self.ask_names_of(b).is_err() {
            return a;
        }
        self.look_soon();
        let origin = self.overlay_origin(a, b);
        // `from_a` layers at the start are those of `a`, and `from_b` layers at the end are those of `b`.
        let mut layers = if a == b { Vec::new() } else { self.layers(&a).to_vec() };
        let mut from_a = layers.len();
        layers.extend_from_slice(self.layers(&b));
        let mut from_b = layers.len() - from_a;
        while layers.len() > MAX_LAYERS {
            let i = self.best_pair(&layers);
            unsafe {
                let merged = self.merge_layers(layers[i], layers[i + 1]);
                layers[i] = merged;
                layers.remove(i + 1);
                // A side keeps a merge of its own layers, so the next `//` with it does not merge them again. Another thread
                // can read the layers of a side.
                let can_keep = !par::is_on();
                if i + 1 < from_a {
                    if can_keep {
                        self.replace_two_layers(a, i, merged);
                    }
                    from_a -= 1;
                } else if i + from_b > layers.len() {
                    let after = layers.len() - i - 1;
                    if can_keep {
                        self.replace_two_layers(b, self.layers(&b).len() - after - 2, merged);
                    }
                    from_b -= 1;
                } else {
                    // Now only this layer lies between those of `a` and those of `b`.
                    (from_a, from_b) = (i, layers.len() - i - 1);
                }
            }
        }
        self.new_overlay(&layers, origin)
    }

    /// The first of the two neighbours that should become one.
    ///
    /// A merge with a much smaller neighbour copies many cells to get rid of a few, so it counts more than what it copies. In
    /// a loop that adds one name at a time, on any side, each cell is then copied a few times, and never n times.
    fn best_pair(&self, layers: &[Word]) -> usize {
        let cost = |&i: &usize| {
            let (x, y) = (self.bound(layers[i]) as u64, self.bound(layers[i + 1]) as u64);
            (x + y) * x.max(y) / x.min(y)
        };
        (0..layers.len() - 1).min_by_key(cost).expect("two layers")
    }

    /// Puts `merged` in the place of the layers `i` and `i + 1` of an overlay.
    unsafe fn replace_two_layers(&mut self, s: Word, i: usize, merged: Word) {
        unsafe {
            let object = self.heap.object(s);
            let count = *object.add(COUNT) as usize;
            debug_assert!(self.is_overlay(s) && *object.add(FLAT) == 0 && i + 1 < count);
            *object.add(LAYERS + i) = merged;
            for next in i + 2..count {
                *object.add(LAYERS + next - 1) = *object.add(LAYERS + next);
            }
            *object.add(COUNT) = count as u32 - 1;
            if (LAYERS + count) % 2 == 1 {
                self.heap.fill_unit(object.add(LAYERS + count - 1));
            }
        }
    }

    fn new_overlay(&mut self, layers: &[Word], origin: OriginId) -> Word {
        crate::count!(self.heap.counts.overlays);
        let bound = layers.iter().map(|&layer| self.bound(layer)).fold(0, u32::saturating_add);
        let object = self.heap.alloc(LAYERS + layers.len());
        unsafe {
            write_pair(object, header(Kind::Overlay, origin), NO_SHAPE);
            *object.add(FLAT) = 0;
            *object.add(BOUND) = bound;
            *object.add(COUNT) = layers.len() as u32;
            for (i, &layer) in layers.iter().enumerate() {
                *object.add(LAYERS + i) = layer;
            }
        }
        word_of(object)
    }

    /// `b` can have no shape yet, so this takes the layers of `b` one at a time.
    fn overlay_origin(&mut self, a: Word, b: Word) -> OriginId {
        let mut origin = self.origin_of(a);
        if origin | self.origin_of(b) == 0 {
            return 0;
        }
        for i in 0..self.layers(&b).len() {
            origin = self.origin_over(origin, self.layers(&b)[i]);
        }
        origin
    }

    /// The origin of a set with the origin `below` and a layer on top of it.
    fn origin_over(&mut self, below: OriginId, layer: Word) -> OriginId {
        match self.origin_of(layer) {
            0 if below == 0 => 0,
            origin => {
                let shape = self.shape_word(layer);
                self.origins.pair(below, origin, shape)
            }
        }
    }

    unsafe fn merge_layers(&mut self, a: Word, b: Word) -> Word {
        let origin = self.origin_over(self.origin_of(a), b);
        unsafe { self.flat_set(&[a, b], origin) }
    }

    /// The `Set` with the cells of all layers.
    unsafe fn flat_set(&mut self, layers: &[Word], origin: OriginId) -> Word {
        unsafe {
            let shapes: Vec<ShapeId> = layers.iter().map(|&layer| self.shape_word(layer)).collect();
            let cells: Vec<*const Word> = layers.iter().map(|&layer| self.all_slots(layer)).collect();
            let shape = self.shapes.union(&shapes);
            let object = self.alloc_set(shape, self.shapes.size(shape) as usize, origin);
            for (part, cells) in shapes.into_iter().zip(cells) {
                place_layer(self.shapes.names(shape), self.shapes.names(part), cells, object.add(SLOTS));
            }
            word_of(object)
        }
    }

    #[inline(never)]
    fn overlay_get(&mut self, s: Word, y: Sym) -> Option<Word> {
        let at = found_at(s, y);
        let found = self.heap.by_word.searches[at];
        let (leaf, slot) = if found.overlay == s && found.name == y {
            (found.leaf, found.slot)
        } else {
            let (leaf, slot) = self.search(s, y).unwrap_or((ERR, 0));
            self.heap.by_word.searches[at] = Found { overlay: s, name: y, leaf, slot };
            (leaf, slot)
        };
        if leaf == ERR { None } else { Some(unsafe { self.read_slot(leaf, slot) }) }
    }

    /// The last layer that has the name.
    fn search(&self, s: Word, y: Sym) -> Option<(Word, u32)> {
        let find = |&layer: &Word| self.shapes.find(self.shape_word(layer), y).map(|slot| (layer, slot));
        self.layers(&s).iter().rev().find_map(find)
    }

    #[inline(never)]
    fn overlay_shape(&mut self, s: Word) -> ShapeId {
        let shapes: Vec<ShapeId> = self.layers(&s).iter().map(|&layer| self.shape_word(layer)).collect();
        let shape = self.shapes.union(&shapes);
        self.look_soon();
        unsafe {
            par::publish(at(s).add(1), shape);
            par::publish(at(s).add(BOUND), self.shapes.size(shape));
        }
        shape
    }

    /// Makes one layer of an overlay, and keeps it.
    #[inline(never)]
    unsafe fn flatten(&mut self, s: Word) -> Word {
        self.shape_of(s);
        let layers = self.layers(&s).to_vec();
        unsafe {
            let flat = match *layers {
                [only] => only,
                _ => self.flat_set(&layers, self.origin_of(s)),
            };
            par::replace(at(s).add(FLAT), 0, flat)
        }
    }
}

/// What `copy_words` writes too much gets its value from the next run, or lies after the end of the new object. This object is the
/// last one, so that memory gets clean again.
#[inline(always)]
unsafe fn copy_runs(runs: &[Run], left: *const Word, right: *const Word, mut to: *mut Word) {
    unsafe {
        for &run in runs {
            let from = if run.is_right() { right } else { left }.add(run.first());
            copy_words(from, to, run.count());
            to = to.add(run.count());
        }
        (to as *mut [u32; 8]).write_unaligned([0; 8]);
    }
}

/// Writes the cells of a layer to the slots of its names. `all` has these names and others.
unsafe fn place_layer(all: &[Sym], names: &[Sym], cells: *const Word, slots: *mut Word) {
    // Each step of a search costs as much as a few steps of the walk.
    let is_small = names.len() * 32 < all.len();
    let mut slot = 0;
    for (i, &name) in names.iter().enumerate() {
        if is_small {
            slot += all[slot..].partition_point(|&other| other < name);
        } else {
            while all[slot] != name {
                slot += 1;
            }
        }
        unsafe { *slots.add(slot) = *cells.add(i) };
        slot += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::state;
    use crate::testing::{Random, check_heap, eval, many, vm, vm_with};
    use crate::vm::Options;
    use std::collections::BTreeMap;

    /// The index of an expected cell in `Models::cells`.
    type Id = usize;
    type Model = BTreeMap<Sym, Id>;

    struct Cell {
        /// `None`: nobody has read this cell of a mapped set yet.
        word: Option<Word>,
        /// For a mapped set: the function, the name, and the cell of the source.
        made_by: Option<(Word, Sym, Id)>,
    }

    /// Sets, and for each one what it must have.
    struct Models {
        vm: Vm,
        random: Random,
        /// These names have another order by bytes than by number.
        names: Vec<Sym>,
        cells: Vec<Cell>,
        known: Vec<(Word, Model)>,
    }

    const KNOWN: usize = 60;

    impl Models {
        fn new(mut vm: Vm, seed: u64, names: u32) -> Models {
            let names = (0..names).map(|i| vm.syms.intern(format!("n{}", i * 7919 % names).as_bytes())).collect();
            let known = vec![(EMPTY_SET, Model::new())];
            Models { vm, random: Random::new(seed), names, cells: Vec::new(), known }
        }

        fn below(&mut self, end: usize) -> usize {
            self.random.below(end as u32) as usize
        }

        fn name(&mut self) -> Sym {
            let i = self.below(self.names.len());
            self.names[i]
        }

        fn new_cell(&mut self) -> Id {
            let number = self.vm.heap.int(self.cells.len() as i64);
            let word = if self.below(2) == 0 { number } else { self.vm.heap.app(FIRST_BUILTIN, &[number]) };
            self.cells.push(Cell { word: Some(word), made_by: None });
            self.cells.len() - 1
        }

        fn word(&self, id: Id) -> Word {
            self.cells[id].word.expect("a cell that was made")
        }

        /// `word` was read where `id` is expected.
        fn same(&mut self, id: Id, word: Word) {
            let Some((f, name, source)) = self.cells[id].made_by.filter(|_| self.cells[id].word.is_none()) else {
                return assert_eq!(self.word(id), word);
            };
            self.cells[id].word = Some(word);
            assert!(is_thunk(word));
            let object = at(word);
            let words = unsafe { [0, 1, 2, 3].map(|i| *object.add(i)) };
            assert_eq!(words[..3], [2 << 2 | state::APPLY, f, sym_word(name)]);
            self.same(source, words[3]);
        }

        fn pick(&mut self) -> (Word, Model) {
            let i = self.below(self.known.len());
            self.known[i].clone()
        }

        fn new_set(&mut self, sizes: &[usize]) -> (Word, Model) {
            let most = sizes[self.below(sizes.len())];
            let mut model = Model::new();
            for _ in 0..self.below(most) {
                let name = self.name();
                model.insert(name, self.new_cell());
            }
            let mut entries: Vec<(Sym, Word)> = model.iter().map(|(&name, &id)| (name, self.word(id))).collect();
            if self.below(2) == 0 {
                return (self.vm.set_from(&entries, 0), model);
            }
            entries.reverse();
            (self.vm.set_of(&mut entries, 0), model)
        }

        fn mapped(&mut self) -> (Word, Model) {
            let (source, model) = self.pick();
            let f = FIRST_BUILTIN + self.random.below(100);
            let set = self.vm.mapped(f, source);
            let mapped = model.into_iter().map(|(name, id)| {
                self.cells.push(Cell { word: None, made_by: Some((f, name, id)) });
                (name, self.cells.len() - 1)
            });
            (set, mapped.collect())
        }

        fn update(&mut self) -> (Word, Model) {
            let (a, mut model) = self.pick();
            let (b, right) = self.pick();
            model.extend(right);
            (self.vm.update(a, b), model)
        }

        /// Adds small sets on one side or on both.
        fn grown(&mut self) -> (Word, Model) {
            let (mut set, mut model) = self.pick();
            let sides = self.below(3);
            for _ in 0..self.below(40) {
                let (small, mut added) = self.new_set(&[2, 2, 5, 20, 80]);
                if sides == 0 || sides == 1 && self.below(2) == 0 {
                    set = self.vm.update(small, set);
                    added.extend(model);
                    model = added;
                } else {
                    set = self.vm.update(set, small);
                    model.extend(added);
                }
            }
            (set, model)
        }

        fn selected(&mut self) -> (Word, Model) {
            let (set, mut model) = self.pick();
            let kept = self.below(9);
            let slots: Vec<u32> = (0..model.len() as u32).filter(|_| self.below(8) < kept).collect();
            let mut slot = 0;
            model.retain(|_, _| {
                slot += 1;
                slots.binary_search(&(slot - 1)).is_ok()
            });
            (self.vm.selected(set, &slots, 0), model)
        }

        fn step(&mut self) {
            let (set, model) = match self.below(16) {
                0..3 => self.new_set(&[1, 3, 20, 100, 300, 600]),
                3..5 => self.mapped(),
                5..7 => self.grown(),
                7 => self.selected(),
                _ => self.update(),
            };
            self.known.push((set, model));
            if self.known.len() > KNOWN {
                let i = self.below(KNOWN);
                self.known.swap_remove(i);
            }
            let (set, model) = self.pick();
            self.check(set, &model);
        }

        fn check(&mut self, set: Word, model: &Model) {
            for _ in 0..4 {
                let name = self.name();
                let cell = self.vm.get(set, name);
                assert_eq!(cell.is_some(), model.contains_key(&name));
                if let Some(cell) = cell {
                    self.same(model[&name], cell);
                }
            }
            match self.below(16) {
                0 => {
                    let shape = self.vm.shape_of(set);
                    assert!(self.vm.shapes.names(shape).iter().eq(model.keys()));
                    for (i, &id) in model.values().enumerate() {
                        let cell = self.vm.slot(set, i as u32);
                        self.same(id, cell);
                    }
                }
                1 => {
                    let slots = self.vm.slots(set).to_vec();
                    self.all_same(model.values().copied(), &slots);
                }
                2 => self.check_by_name(set, model),
                3 => assert_eq!(self.vm.set_size(set) as usize, model.len()),
                _ => {}
            }
        }

        fn all_same(&mut self, ids: impl ExactSizeIterator<Item = Id>, cells: &[Word]) {
            assert_eq!(ids.len(), cells.len());
            for (id, &cell) in ids.zip(cells) {
                self.same(id, cell);
            }
        }

        fn check_by_name(&mut self, set: Word, model: &Model) {
            let mut sorted: Vec<(Sym, Id)> = model.iter().map(|(&name, &id)| (name, id)).collect();
            sorted.sort_by_key(|entry| self.vm.syms.text(entry.0).to_vec());
            let names = self.vm.names_by_name(set);
            let names = self.vm.heap.items(names).unwrap();
            assert!(names.iter().copied().eq(sorted.iter().map(|entry| sym_word(entry.0))));
            let shape = self.vm.shape_of(set);
            for (k, &(name, id)) in sorted.iter().enumerate() {
                let found = self.vm.nth_by_name(set, shape, k as u32);
                assert_eq!(found.0, name);
                self.same(id, found.1);
            }
            let cells = self.vm.values_by_name(set);
            let cells = self.vm.heap.items(cells).unwrap().to_vec();
            self.all_same(sorted.iter().map(|entry| entry.1), &cells);
        }
    }

    /// A debug build is slow.
    const STEPS: u32 = match (cfg!(miri), cfg!(debug_assertions)) {
        (true, _) => 40,
        (_, true) => 5_000,
        _ => 100_000,
    };

    /// Random operations on sets of all forms and sizes.
    #[test]
    fn sets_are_like_maps() {
        let (_lock, vm) = vm();
        let (steps, names) = (STEPS, if cfg!(miri) { 400 } else { 700 });
        let mut models = Models::new(vm, 7, names);
        for step in 0..steps {
            models.step();
            if step % (steps / 4) == 0 {
                check_heap(&models.vm);
            }
        }
        check_heap(&models.vm);
    }

    /// Few names, so nearly all sets are small and most plans are known.
    #[test]
    fn small_sets_are_like_maps() {
        let (_lock, vm) = vm();
        let mut models = Models::new(vm, 8, 12);
        for _ in 0..STEPS {
            models.step();
        }
        check_heap(&models.vm);
    }

    /// The bytes of the heap and of the shapes that `make` takes.
    fn cost(vm: &mut Vm, make: impl FnOnce(&mut Vm)) -> usize {
        let bytes = |vm: &Vm| vm.heap.used().0 + vm.shapes.bytes();
        let before = bytes(vm);
        make(vm);
        bytes(vm) - before
    }

    const MANY: u32 = if cfg!(miri) { 330 } else { 100_000 };

    /// A set with `MANY` names from a loop that adds one name at a time.
    fn grow(vm: &mut Vm, on_the_left: impl Fn(u32) -> bool) -> Word {
        let mut set = EMPTY_SET;
        for i in 0..MANY {
            let one = vm.single(i * 7919 % MANY, small_int_word(i as i64).unwrap(), 0);
            set = if on_the_left(i) { vm.update(one, set) } else { vm.update(set, one) };
        }
        set
    }

    #[test]
    fn a_growing_set_stays_small() {
        let (_lock, mut vm) = vm();
        let sides: [fn(u32) -> bool; 4] = [|_| false, |_| true, |i| i % 2 == 0, |i| i / 100 % 2 == 0];
        for on_the_left in sides {
            let cost = cost(&mut vm, |vm| {
                let set = grow(vm, on_the_left);
                for i in [0, 5, MANY - 1] {
                    assert_eq!(vm.get(set, i * 7919 % MANY), small_int_word(i as i64));
                }
                assert_eq!(vm.get(set, MANY), None);
                assert_eq!(vm.set_size(set), MANY);
                assert_eq!(vm.slots(set).len(), MANY as usize);
            });
            // One set of this size has 4 bytes for each cell and 4 for each name.
            assert!(cfg!(miri) || cost < 100 * 8 * MANY as usize, "{cost}");
        }
        check_heap(&vm);
    }

    /// All these sets come from the same one, so a merge must not happen again for each of them.
    #[test]
    fn a_large_set_with_many_users() {
        let (_lock, mut vm) = vm();
        for size in [MANY, MANY - 1, MANY / 3] {
            let mut large = EMPTY_SET;
            for i in 0..size {
                let one = vm.single(i, TRUE, 0);
                large = vm.update(large, one);
            }
            let users = MANY / 10;
            let cost = cost(&mut vm, |vm| {
                for i in 0..users {
                    let one = vm.single(MANY + i, FALSE, 0);
                    let user = if i % 2 == 0 { vm.update(large, one) } else { vm.update(one, large) };
                    assert_eq!((vm.get(user, MANY + i), vm.get(user, 0)), (Some(FALSE), Some(TRUE)));
                }
            });
            assert!(cfg!(miri) || cost < 40 * 8 * MANY as usize, "{cost}");
        }
        check_heap(&vm);
    }

    #[test]
    fn a_mapped_set_makes_each_cell_once() {
        let (_lock, mut vm) = vm();
        let source = vm.set_from(&[(3, TRUE), (5, FALSE)], 0);
        let mapped = vm.mapped(FIRST_BUILTIN, source);
        let cell = vm.get(mapped, 5).unwrap();
        assert!(is_thunk(cell));
        assert_eq!(vm.get(mapped, 5), Some(cell));
        assert_eq!(vm.slots(mapped)[1], cell);
        assert_eq!(vm.get(mapped, 4), None);
        assert_eq!(vm.mapped(FIRST_BUILTIN, EMPTY_SET), EMPTY_SET);
    }

    /// Nix can see whether two sets are the same one.
    #[test]
    fn which_sets_are_new_ones() {
        let (_lock, mut vm) = vm();
        for size in [3, 1000] {
            let entries: Vec<(Sym, Word)> = (0..size).map(|name| (name, TRUE)).collect();
            let set = vm.set_from(&entries, 0);
            assert_eq!(vm.update(set, EMPTY_SET), set);
            assert_eq!(vm.update(EMPTY_SET, set), set);
            assert_ne!(vm.update(set, set), set);
            let all: Vec<u32> = (0..size).collect();
            assert_ne!(vm.selected(set, &all, 0), set);
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "wrong cell")]
    fn the_check_finds_a_hole() {
        let (_lock, mut vm) = vm();
        vm.set_from(&[(3, TRUE), (5, HOLE)], 0);
        check_heap(&vm);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "no object starts")]
    fn a_debug_build_finds_a_wrong_word() {
        let (_lock, mut vm) = vm();
        let set = vm.set_from(&[(3, TRUE), (5, TRUE)], 0);
        vm.get(set + 1, 3);
    }

    /// Nix 2.36.0 gives the same checksums.
    #[test]
    #[cfg_attr(miri, ignore = "takes many minutes")]
    fn sets_are_like_those_of_nix() {
        let all = "all: check: builtins.foldl' (n: x: let y = n * 31 + x; in y - y / 1000003 * 1000003) all";
        let numbers = "map (x: if x == null then 2000 else if x == true then 1 else if x == false then 0 else x) check";
        let make = include_str!("sets.nix");
        let sum = |seed: u32| {
            eval(&format!("builtins.foldl' ({all} ({numbers})) 0 (({make}) {{ steps = 300; seed = {seed}; }})"))
        };
        assert_eq!([1, 2, 3].map(sum), ["19802", "714443", "695285"]);
    }

    #[test]
    fn two_threads_that_fill_a_hole_have_one_cell() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let set = vm.eval_text(b"builtins.mapAttrs (name: value: [ value ]) { a = 1; b = 2; c = 3; }", b"/");
        let set = vm.forced(set).expect("a set");
        // SAFETY: a set with these slots. Two threads can both see the hole, and both come here.
        let (hole, first, second) = unsafe {
            let slot = at(set).add(SLOTS + 1);
            (slot.read(), vm.fill_hole(set, 1), vm.fill_hole(set, 1))
        };
        assert_eq!((hole, second, vm.slot(set, 1)), (HOLE, first, first));
    }

    #[test]
    fn the_words_after_a_new_set_are_clean() {
        let (_lock, mut vm) = vm();
        for size in 1..40 {
            let set = |start: usize| (0..size).map(|i| format!("a{} = {i}; ", start + 2 * i)).collect::<String>();
            let text = format!("{{ {}}} // {{ {}}}", set(0), set(size / 2 * 2 + 1));
            let cell = vm.eval_text(text.as_bytes(), b"/");
            vm.forced(cell).expect("a set");
            // SAFETY: the end of a part of the heap.
            let after = unsafe { at(vm.heap.own_ends().objects).cast::<[u32; 8]>().read() };
            assert_eq!(after, [0; 8], "{size}");
        }
    }
}
