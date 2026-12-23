//! Sets. A set has one of three forms:
//!
//! - `Set`: a shape and its slots.
//! - `Mapped`: the result of `mapAttrs`. A slot is `HOLE` until somebody reads it.
//! - `Overlay`: `left // right` of large sets. Its names and its slots are only made if somebody needs all of them.
//!
//! All functions take a value word that is a set, if they do not say something else.

use crate::heap::{SLOTS, at, header, kind_at, word_of, write_pair};
use crate::shape::{FROM_RIGHT, PlanId, merge_names};
use crate::table::pair;
use crate::vm::Vm;
use crate::word::*;

/// `a // b` with this many names or more makes an overlay.
const OVERLAY_NAMES: u32 = 256;
/// The shape word of an overlay whose names nobody needed yet.
const NO_SHAPE: u32 = 0xFFFF_FFFE;
/// A search in an overlay goes through all its layers, so a chain of them gets no deeper than this.
const MAX_DEPTH: u32 = 64;

// The words of an overlay.
const LEFT: usize = 2;
const RIGHT: usize = 3;
const FLAT: usize = 4;
const BOUND: usize = 5;

#[derive(Clone, Copy)]
struct Found {
    overlay: Word,
    name: Sym,
    /// A set that is no overlay, or `ERR` if the name is absent.
    leaf: Word,
    slot: u32,
}

/// The fields of `Vm` for this module.
pub struct SetState {
    /// The last searches in overlays.
    found: Vec<Found>,
}

const FOUND: usize = 4096;

impl SetState {
    pub fn new() -> SetState {
        SetState { found: vec![Found { overlay: 0, name: 0, leaf: ERR, slot: 0 }; FOUND] }
    }
}

#[inline(always)]
fn found_at(overlay: Word, name: Sym) -> usize {
    let mixed = (overlay as usize).wrapping_mul(0x9E37_79B1) ^ (name as usize).wrapping_mul(0x85EB_CA77);
    (mixed >> 8) % FOUND
}

#[inline(always)]
unsafe fn is_overlay(s: Word) -> bool {
    s != EMPTY_SET && unsafe { kind_at(at(s)) } == Kind::Overlay as u32
}

/// A set that is no overlay: an overlay with a flat set acts as that one.
#[inline(always)]
unsafe fn settled(s: Word) -> Word {
    unsafe { if is_overlay(s) && *at(s).add(FLAT) != 0 { *at(s).add(FLAT) } else { s } }
}

impl Vm {
    #[inline(always)]
    pub fn is_set(&self, w: Word) -> bool {
        const SETS: u32 = 1 << Kind::Set as u32 | 1 << Kind::Mapped as u32 | 1 << Kind::Overlay as u32;
        if is_obj(w) { SETS >> unsafe { kind_at(at(w)) } & 1 != 0 } else { w == EMPTY_SET }
    }

    pub fn origin_of(&self, s: Word) -> OriginId {
        if s == EMPTY_SET { 0 } else { unsafe { *at(s) >> 8 } }
    }

    /// The names. For an overlay, this merges the names of both sides.
    #[inline(always)]
    pub fn shape_of(&mut self, s: Word) -> ShapeId {
        if s == EMPTY_SET {
            return crate::shape::EMPTY;
        }
        let shape = unsafe { *at(s).add(1) };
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
        unsafe {
            if is_overlay(s) {
                return self.overlay_get(s, y);
            }
            let slot = self.shapes.find(*at(s).add(1), y)?;
            Some(self.read_slot(s, slot))
        }
    }

    /// The cell word at an index of the shape.
    pub fn slot(&mut self, s: Word, i: u32) -> Word {
        let s = unsafe { settled(s) };
        if unsafe { is_overlay(s) } {
            let shape = self.shape_of(s);
            let name = self.shapes.names(shape)[i as usize];
            return self.overlay_get(s, name).expect("a name of the shape");
        }
        unsafe { self.read_slot(s, i) }
    }

    /// The k-th name in byte order, and its cell. `shape` is `shape_of(s)`.
    pub fn nth_by_name(&mut self, s: Word, shape: ShapeId, k: u32) -> (Sym, Word) {
        self.shapes.order(shape, &self.syms);
        let (name, slot) = self.shapes.nth_by_name(shape, k);
        (name, self.slot(s, slot))
    }

    /// All cells in the order of the shape. This fills a mapped set and makes an overlay flat.
    pub fn slots(&mut self, s: Word) -> &[Word] {
        if s == EMPTY_SET {
            return &[];
        }
        unsafe {
            let slots = self.all_slots(s);
            let n = self.shapes.size(*at(s).add(1));
            std::slice::from_raw_parts(slots, n as usize)
        }
    }

    #[inline(always)]
    unsafe fn read_slot(&mut self, s: Word, i: u32) -> Word {
        unsafe {
            debug_assert!(!is_overlay(s) && i < self.shapes.size(*at(s).add(1)));
            let cell = *at(s).add(SLOTS + i as usize);
            if cell == HOLE { self.fill_hole(s, i) } else { cell }
        }
    }

    /// `s` is not empty.
    #[inline(always)]
    pub(crate) unsafe fn all_slots(&mut self, s: Word) -> *const Word {
        unsafe {
            if kind_at(at(s)) == Kind::Set as u32 {
                return at(s).add(SLOTS);
            }
            self.fill_all(s)
        }
    }

    #[inline(never)]
    unsafe fn fill_all(&mut self, s: Word) -> *const Word {
        unsafe {
            if is_overlay(s) {
                let flat = self.flatten(s);
                return at(flat).add(SLOTS);
            }
            for i in 0..self.shapes.size(*at(s).add(1)) {
                self.read_slot(s, i);
            }
            at(s).add(SLOTS)
        }
    }

    /// Makes the cell `f name value` of a mapped set.
    #[inline(never)]
    unsafe fn fill_hole(&mut self, s: Word, i: u32) -> Word {
        unsafe {
            let object = at(s);
            let shape = *object.add(1);
            let after = object.add(SLOTS + self.shapes.size(shape) as usize);
            let (f, source) = (*after, *after.add(1));
            let name = self.shapes.names(shape)[i as usize];
            let value = self.slot(source, i);
            let cell = self.heap.app(f, &[sym_word(name), value]);
            *object.add(SLOTS + i as usize) = cell;
            cell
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
        let names: Vec<Sym> = sorted.iter().map(|entry| entry.0).collect();
        let shape = self.shapes.intern(&names);
        self.new_set(shape, o, |slots| {
            for (slot, entry) in slots.iter_mut().zip(sorted) {
                *slot = entry.1;
            }
        })
    }

    /// The set with one name.
    pub fn single(&mut self, y: Sym, cell: Word, o: OriginId) -> Word {
        let shape = self.shapes.single(y);
        self.new_set(shape, o, |slots| slots[0] = cell)
    }

    /// Changes a cell of a set that nobody has seen yet.
    pub(crate) fn fill_slot(&mut self, s: Word, name: Sym, cell: Word) {
        let shape = self.shape_of(s);
        let slot = self.shapes.find(shape, name).expect("a name of the set");
        unsafe { *at(s).add(SLOTS + slot as usize) = cell };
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
            self.heap.list_of(n, |_, i| *slots.add(order[i] as usize))
        }
    }

    /// The set of the names at some indexes of the shape, which are in ascending order.
    pub fn selected(&mut self, s: Word, slots: &[u32], o: OriginId) -> Word {
        if slots.is_empty() {
            return EMPTY_SET;
        }
        let shape = self.shape_of(s);
        let names = self.shapes.names(shape);
        let names: Vec<Sym> = slots.iter().map(|&slot| names[slot as usize]).collect();
        let shape = self.shapes.intern(&names);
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

    /// `mapAttrs f s`. It forces nothing.
    pub fn mapped(&mut self, f: Word, s: Word) -> Word {
        if s == EMPTY_SET {
            return s;
        }
        let shape = self.shape_of(s);
        let n = self.shapes.size(shape) as usize;
        let object = self.heap.alloc(SLOTS + n + 2);
        unsafe {
            write_pair(object, header(Kind::Mapped, 0), shape);
            for i in 0..n {
                *object.add(SLOTS + i) = HOLE;
            }
            *object.add(SLOTS + n) = f;
            *object.add(SLOTS + n + 1) = s;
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
            return a;
        }
        unsafe {
            let (a, b) = (settled(a), settled(b));
            if self.bound(a) + self.bound(b) >= OVERLAY_NAMES {
                return self.overlay(a, b);
            }
            let plan = self.shapes.merge(*at(a).add(1), *at(b).add(1));
            self.update_by_plan(plan, a, b)
        }
    }

    /// Neither side is empty or an overlay.
    #[inline(always)]
    unsafe fn update_by_plan(&mut self, plan: PlanId, a: Word, b: Word) -> Word {
        unsafe {
            let origin = self.update_origin(plan, a, b);
            let (left, right) = (self.all_slots(a), self.all_slots(b));
            let (shape, entries) = {
                let plan = self.shapes.plan_mut(plan);
                (plan.shape, plan.entries)
            };
            let n = self.shapes.size(shape) as usize;
            let object = self.alloc_set(shape, n, origin);
            let slots = object.add(SLOTS);
            for i in 0..n {
                let entry = *entries.add(i);
                *slots.add(i) = if entry & FROM_RIGHT == 0 {
                    *left.add(entry as usize)
                } else {
                    *right.add((entry & !FROM_RIGHT) as usize)
                };
            }
            word_of(object)
        }
    }

    /// The same two literals meet again and again, so a plan keeps the last answer.
    #[inline(always)]
    unsafe fn update_origin(&mut self, plan: PlanId, a: Word, b: Word) -> OriginId {
        let (left, right) = unsafe { (*at(a) >> 8, *at(b) >> 8) };
        if left | right == 0 {
            return 0;
        }
        let last = self.shapes.plan_mut(plan).origins;
        if (last.0, last.1) == (left, right) {
            return last.2;
        }
        let origin = self.origins.pair(left, right, unsafe { *at(b).add(1) });
        self.shapes.plan_mut(plan).origins = (left, right, origin);
        origin
    }

    /// An upper bound for the number of names. `s` is settled and not empty.
    #[inline(always)]
    unsafe fn bound(&self, s: Word) -> u32 {
        unsafe { if is_overlay(s) { *at(s).add(BOUND) & 0xFF_FFFF } else { self.shapes.size(*at(s).add(1)) } }
    }

    unsafe fn depth(&self, s: Word) -> u32 {
        unsafe { if is_overlay(s) { *at(s).add(BOUND) >> 24 } else { 0 } }
    }

    /// Layers grow by a factor, so a loop that adds one name at a time writes O(n log n) slots and not O(n * n).
    #[inline(never)]
    unsafe fn overlay(&mut self, mut a: Word, mut b: Word) -> Word {
        unsafe {
            loop {
                if is_overlay(a) {
                    let right = settled(*at(a).add(RIGHT));
                    if self.bound(right) <= 2 * self.bound(b) {
                        b = self.merge_flat(right, b);
                        a = settled(*at(a).add(LEFT));
                        continue;
                    }
                }
                if is_overlay(b) {
                    let left = settled(*at(b).add(LEFT));
                    if self.bound(left) <= 2 * self.bound(a) {
                        a = self.merge_flat(a, left);
                        b = settled(*at(b).add(RIGHT));
                        continue;
                    }
                }
                break;
            }
            let depth = 1 + self.depth(a).max(self.depth(b));
            if depth > MAX_DEPTH {
                return self.merge_flat(a, b);
            }
            self.new_overlay(a, b, depth)
        }
    }

    unsafe fn new_overlay(&mut self, a: Word, b: Word, depth: u32) -> Word {
        crate::count!(self.heap.counts.overlays);
        unsafe {
            let bound = (self.bound(a) + self.bound(b)).min(0xFF_FFFF);
            let shape = if (*at(a) >> 8) | (*at(b) >> 8) == 0 { NONE } else { self.shape_of(b) };
            let origin = if shape == NONE { 0 } else { self.origins.pair(*at(a) >> 8, *at(b) >> 8, shape) };
            let object = self.heap.alloc(6);
            write_pair(object, header(Kind::Overlay, origin), NO_SHAPE);
            *object.add(LEFT) = a;
            *object.add(RIGHT) = b;
            *object.add(FLAT) = 0;
            *object.add(BOUND) = bound | depth << 24;
            word_of(object)
        }
    }

    /// `a // b` as a `Set`, without a plan.
    unsafe fn merge_flat(&mut self, a: Word, b: Word) -> Word {
        unsafe {
            let (left_shape, right_shape) = (self.shape_of(a), self.shape_of(b));
            let (left, right) = (self.all_slots(a), self.all_slots(b));
            let shape = self.shapes.union(left_shape, right_shape);
            let origin = match (*at(a) >> 8, *at(b) >> 8) {
                (0, 0) => 0,
                (x, y) => self.origins.pair(x, y, right_shape),
            };
            let object = self.alloc_set(shape, self.shapes.size(shape) as usize, origin);
            let mut slot = object.add(SLOTS);
            merge_names(self.shapes.names(left_shape), self.shapes.names(right_shape), |_, entry| {
                *slot = if entry & FROM_RIGHT == 0 {
                    *left.add(entry as usize)
                } else {
                    *right.add((entry & !FROM_RIGHT) as usize)
                };
                slot = slot.add(1);
            });
            word_of(object)
        }
    }

    #[inline(never)]
    fn overlay_get(&mut self, s: Word, y: Sym) -> Option<Word> {
        let at = found_at(s, y);
        let found = self.sets.found[at];
        let (leaf, slot) = if found.overlay == s && found.name == y {
            (found.leaf, found.slot)
        } else {
            let (leaf, slot) = self.search(s, y).unwrap_or((ERR, 0));
            self.sets.found[at] = Found { overlay: s, name: y, leaf, slot };
            (leaf, slot)
        };
        if leaf == ERR { None } else { Some(unsafe { self.read_slot(leaf, slot) }) }
    }

    /// The last set below `s` that has the name.
    fn search(&self, mut s: Word, y: Sym) -> Option<(Word, u32)> {
        unsafe {
            loop {
                s = settled(s);
                if !is_overlay(s) {
                    return self.shapes.find(*at(s).add(1), y).map(|slot| (s, slot));
                }
                if let Some(found) = self.search(*at(s).add(RIGHT), y) {
                    return Some(found);
                }
                s = *at(s).add(LEFT);
            }
        }
    }

    #[inline(never)]
    fn overlay_shape(&mut self, s: Word) -> ShapeId {
        unsafe {
            let flat = settled(s);
            let shape = if flat != s {
                *at(flat).add(1)
            } else {
                let left = self.shape_of(*at(s).add(LEFT));
                let right = self.shape_of(*at(s).add(RIGHT));
                self.shapes.union(left, right)
            };
            *at(s).add(1) = shape;
            shape
        }
    }

    /// Makes all slots of an overlay, as a `Set` that it keeps.
    #[inline(never)]
    fn flatten(&mut self, s: Word) -> Word {
        unsafe {
            if settled(s) != s {
                return settled(s);
            }
            let mut layers = Vec::new();
            self.collect_layers(s, &mut layers);
            while layers.len() > 1 {
                layers = layers.chunks(2).map(merge_layers).collect();
            }
            let flat = self.set_from(&layers[0], self.origin_of(s));
            *at(s).add(1) = *at(flat).add(1);
            *at(s).add(FLAT) = flat;
            flat
        }
    }

    unsafe fn collect_layers(&mut self, s: Word, layers: &mut Vec<Vec<(Sym, Word)>>) {
        unsafe {
            let s = settled(s);
            if is_overlay(s) {
                self.collect_layers(*at(s).add(LEFT), layers);
                self.collect_layers(*at(s).add(RIGHT), layers);
                return;
            }
            let slots = self.all_slots(s);
            let names = self.shapes.names(*at(s).add(1));
            layers.push(names.iter().enumerate().map(|(i, &name)| (name, *slots.add(i))).collect());
        }
    }
}

/// One or two layers as one.
fn merge_layers(layers: &[Vec<(Sym, Word)>]) -> Vec<(Sym, Word)> {
    let [a, b] = layers else { return layers[0].clone() };
    let mut both = Vec::with_capacity(a.len() + b.len());
    let mut i = 0;
    for &entry in b {
        while i < a.len() && a[i].0 < entry.0 {
            both.push(a[i]);
            i += 1;
        }
        if i < a.len() && a[i].0 == entry.0 {
            i += 1;
        }
        both.push(entry);
    }
    both.extend_from_slice(&a[i..]);
    both
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Random, vm};
    use std::collections::BTreeMap;

    type Model = BTreeMap<Sym, Word>;

    fn check(vm: &mut Vm, set: Word, model: &Model, random: &mut Random) {
        for _ in 0..8 {
            let y = random.below(700);
            assert_eq!(vm.get(set, y), model.get(&y).copied());
        }
        match random.below(3) {
            0 => {
                let shape = vm.shape_of(set);
                assert!(vm.shapes.names(shape).iter().eq(model.keys()));
                for (i, (_, &cell)) in model.iter().enumerate() {
                    assert_eq!(vm.slot(set, i as u32), cell);
                }
            }
            1 => assert!(vm.slots(set).iter().eq(model.values())),
            _ => {}
        }
    }

    /// `update` on sets of all sizes, against a map.
    #[test]
    fn update_is_like_a_map() {
        let (_lock, mut vm) = vm();
        let mut random = Random::new(7);
        let mut known: Vec<(Word, Model)> = vec![(EMPTY_SET, Model::new())];
        for step in 0..20_000 {
            if step % 3 == 0 {
                let size = [1, 3, 20, 200, 500][random.below(5) as usize];
                let model: Model = (0..random.below(size)).map(|_| (random.below(700), small(&mut random))).collect();
                let sorted: Vec<(Sym, Word)> = model.iter().map(|(&y, &w)| (y, w)).collect();
                known.push((vm.set_from(&sorted, 0), model));
            } else {
                let (a, b) = (random.below(known.len() as u32), random.below(known.len() as u32));
                let ((a, left), (b, right)) = (&known[a as usize], &known[b as usize]);
                let mut model = left.clone();
                model.extend(right);
                let set = vm.update(*a, *b);
                check(&mut vm, set, &model, &mut random);
                known.push((set, model));
            }
            if known.len() > 60 {
                known.swap_remove(random.below(60) as usize);
            }
        }
    }

    fn small(random: &mut Random) -> Word {
        small_int_word(random.below(1000) as i64).unwrap()
    }

    /// Adds 100,000 names one at a time, on the right and on the left.
    #[test]
    fn a_growing_set_stays_small() {
        let (_lock, mut vm) = vm();
        for left in [false, true] {
            let before = vm.heap.used().0;
            let mut set = EMPTY_SET;
            for i in 0..100_000 {
                let one = vm.single(i * 7919 % 100_003, i, 0);
                set = if left { vm.update(one, set) } else { vm.update(set, one) };
            }
            assert_eq!(vm.get(set, 7919 * 5), Some(5));
            assert_eq!(vm.set_size(set), 100_000);
            assert!(vm.heap.used().0 - before < 60 << 20);
        }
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
}
