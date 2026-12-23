//! Shapes: the sorted names of a set, shared by all sets that have them.
//!
//! The same shape number means the same names, and the other way round. Name arrays never move, start at a multiple of
//! 32 bytes, and are filled up with `NONE` to whole lanes of 8.

use crate::lanes::eq8;
use crate::sym::Syms;
use crate::table::{NumberMap, pair};
use crate::word::{NONE, OriginId, ShapeId, Sym};

pub type PlanId = u32;

/// In a plan: the slot comes from the right set.
pub const FROM_RIGHT: u32 = 1 << 31;

pub const EMPTY: ShapeId = 0;

#[repr(C)]
pub struct Shape {
    pub names: *const Sym,
    pub n: u32,
    hash: u32,
    /// Start in `orders`, or `NONE`.
    order: u32,
    pad: u32,
}

/// How to make `a // b` for two shapes.
pub struct Plan {
    /// One entry for each slot of the result: a slot of `a`, or `FROM_RIGHT` and a slot of `b`.
    pub entries: *const u32,
    pub shape: ShapeId,
    /// The last two origins that met here, and the origin of their result.
    pub origins: (OriginId, OriginId, OriginId),
}

#[derive(Clone, Copy)]
#[repr(align(32))]
struct Lane([u32; 8]);

const CHUNK_LANES: usize = 1 << 15;

/// Arrays that never move.
struct Arena {
    chunks: Vec<Vec<Lane>>,
}

impl Arena {
    fn add(&mut self, words: &[u32]) -> *const u32 {
        let lanes = words.len().div_ceil(8).max(1);
        let full = self.chunks.last().is_none_or(|chunk| chunk.capacity() - chunk.len() < lanes);
        if full {
            self.chunks.push(Vec::with_capacity(CHUNK_LANES.max(lanes)));
        }
        let chunk = self.chunks.last_mut().unwrap();
        let first = chunk.len();
        for part in words.chunks(8) {
            let mut lane = Lane([NONE; 8]);
            lane.0[..part.len()].copy_from_slice(part);
            chunk.push(lane);
        }
        if words.is_empty() {
            chunk.push(Lane([NONE; 8]));
        }
        unsafe { chunk.as_ptr().add(first) as *const u32 }
    }
}

pub struct Shapes {
    shapes: Vec<Shape>,
    /// Shape number + 1, or 0.
    slots: Vec<u32>,
    orders: Vec<u32>,
    plans: Vec<Plan>,
    plan_of: NumberMap,
    /// The shape of all names of two shapes, without a plan.
    union_of: NumberMap,
    /// The shape with only this name.
    single: NumberMap,
    arena: Arena,
}

fn hash_names(names: &[Sym]) -> u32 {
    let mut state = names.len() as u64;
    for &name in names {
        state = (state.rotate_left(5) ^ name as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    (state >> 32) as u32
}

/// The first eight bytes as a number that has their order. A shorter text gets zeros.
fn first_bytes(text: &[u8]) -> u64 {
    if let Some(bytes) = text.first_chunk::<8>() {
        return u64::from_be_bytes(*bytes);
    }
    let mut bytes = [0; 8];
    bytes[..text.len()].copy_from_slice(text);
    u64::from_be_bytes(bytes)
}

impl Shapes {
    pub fn new() -> Shapes {
        let mut shapes = Shapes {
            shapes: Vec::with_capacity(1 << 15),
            slots: vec![0; 1 << 16],
            orders: Vec::new(),
            plans: Vec::with_capacity(1 << 13),
            plan_of: NumberMap::new(1 << 14),
            union_of: NumberMap::new(1 << 8),
            single: NumberMap::new(1 << 12),
            arena: Arena { chunks: Vec::new() },
        };
        shapes.intern(&[]);
        shapes
    }

    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    #[inline(always)]
    pub fn shape(&self, s: ShapeId) -> &Shape {
        &self.shapes[s as usize]
    }

    /// The number of names.
    #[inline(always)]
    pub fn size(&self, s: ShapeId) -> u32 {
        self.shape(s).n
    }

    #[inline(always)]
    pub fn names(&self, s: ShapeId) -> &[Sym] {
        let shape = self.shape(s);
        unsafe { std::slice::from_raw_parts(shape.names, shape.n as usize) }
    }

    /// `sorted` is in the order of symbol numbers, without double names.
    pub fn intern(&mut self, sorted: &[Sym]) -> ShapeId {
        debug_assert!(sorted.is_sorted_by(|a, b| a < b));
        let hash = hash_names(sorted);
        let mask = self.slots.len() - 1;
        let mut at = hash as usize;
        while self.slots[at & mask] != 0 {
            let found = self.slots[at & mask] - 1;
            if self.shape(found).hash == hash && self.names(found) == sorted {
                return found;
            }
            at += 1;
        }
        self.add(sorted, hash, at & mask)
    }

    #[cold]
    fn add(&mut self, sorted: &[Sym], hash: u32, slot: usize) -> ShapeId {
        let names = self.arena.add(sorted);
        self.shapes.push(Shape { names, n: sorted.len() as u32, hash, order: NONE, pad: 0 });
        self.slots[slot] = self.shapes.len() as u32;
        if self.shapes.len() * 2 > self.slots.len() {
            self.grow();
        }
        self.shapes.len() as u32 - 1
    }

    fn grow(&mut self) {
        let mask = self.slots.len() * 2 - 1;
        self.slots = vec![0; mask + 1];
        for (number, shape) in self.shapes.iter().enumerate() {
            let mut at = shape.hash as usize;
            while self.slots[at & mask] != 0 {
                at += 1;
            }
            self.slots[at & mask] = number as u32 + 1;
        }
    }

    /// The shape with only this name.
    pub fn single(&mut self, y: Sym) -> ShapeId {
        if let Some(shape) = self.single.get(y as u64) {
            return shape;
        }
        let shape = self.intern(&[y]);
        self.single.insert(y as u64, shape);
        shape
    }

    /// The slot of a name.
    #[inline(always)]
    pub fn find(&self, s: ShapeId, y: Sym) -> Option<u32> {
        let shape = self.shape(s);
        if shape.n > 8 {
            return find_large(shape, y);
        }
        let found = unsafe { eq8(&*(shape.names as *const [u32; 8]), y) };
        if found != 0 { Some(found.trailing_zeros()) } else { None }
    }

    /// The slots in byte order of the names.
    pub fn order(&mut self, s: ShapeId, y: &Syms) -> &[u32] {
        if self.shape(s).order == NONE {
            self.sort_names(s, y);
        }
        let shape = self.shape(s);
        &self.orders[shape.order as usize..][..shape.n as usize]
    }

    /// The names, and the slots in byte order of the names. Somebody must have called `order` for this shape.
    pub fn ordered(&self, s: ShapeId) -> (&[Sym], &[u32]) {
        let shape = self.shape(s);
        (self.names(s), &self.orders[shape.order as usize..][..shape.n as usize])
    }

    /// The k-th name in byte order, and its slot. Somebody must have called `order` for this shape.
    #[inline(always)]
    pub fn nth_by_name(&self, s: ShapeId, k: u32) -> (Sym, u32) {
        let shape = self.shape(s);
        let slot = self.orders[(shape.order + k) as usize];
        (self.names(s)[slot as usize], slot)
    }

    #[cold]
    fn sort_names(&mut self, s: ShapeId, y: &Syms) {
        // The first bytes decide most comparisons.
        let mut order: Vec<(u64, Sym, u32)> = self
            .names(s)
            .iter()
            .enumerate()
            .map(|(slot, &name)| (first_bytes(y.text(name)), name, slot as u32))
            .collect();
        order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| y.text(a.1).cmp(y.text(b.1))));
        self.shapes[s as usize].order = self.orders.len() as u32;
        self.orders.extend(order.iter().map(|entry| entry.2));
    }

    /// The plan for `a // b`.
    #[inline(always)]
    pub fn merge(&mut self, a: ShapeId, b: ShapeId) -> PlanId {
        match self.plan_of.get(pair(a, b)) {
            Some(plan) => plan,
            None => self.make_plan(a, b),
        }
    }

    #[inline(never)]
    fn make_plan(&mut self, a: ShapeId, b: ShapeId) -> PlanId {
        let mut names = Vec::new();
        let mut entries = Vec::new();
        merge_names(self.names(a), self.names(b), |name, entry| {
            names.push(name);
            entries.push(entry);
        });
        let shape = self.intern(&names);
        let entries = self.arena.add(&entries);
        self.plans.push(Plan { entries, shape, origins: (0, 0, 0) });
        let plan = self.plans.len() as u32 - 1;
        self.plan_of.insert(pair(a, b), plan);
        plan
    }

    pub fn plan(&self, p: PlanId) -> (ShapeId, &[u32]) {
        let plan = &self.plans[p as usize];
        let n = self.size(plan.shape) as usize;
        (plan.shape, unsafe { std::slice::from_raw_parts(plan.entries, n) })
    }

    #[inline(always)]
    pub(crate) fn plan_mut(&mut self, p: PlanId) -> &mut Plan {
        &mut self.plans[p as usize]
    }

    /// The shape with the names of both. It is for large sets, which get no plan.
    pub fn union(&mut self, a: ShapeId, b: ShapeId) -> ShapeId {
        if let Some(shape) = self.union_of.get(pair(a, b)) {
            return shape;
        }
        let mut names = Vec::with_capacity(self.size(a).max(self.size(b)) as usize);
        merge_names(self.names(a), self.names(b), |name, _| names.push(name));
        let shape = self.intern(&names);
        self.union_of.insert(pair(a, b), shape);
        shape
    }
}

/// Gives each name of two sorted lists once, with the entry of a plan: the right side wins.
pub fn merge_names(a: &[Sym], b: &[Sym], mut each: impl FnMut(Sym, u32)) {
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if j == b.len() || i < a.len() && a[i] < b[j] {
            each(a[i], i as u32);
            i += 1;
        } else {
            if i < a.len() && a[i] == b[j] {
                i += 1;
            }
            each(b[j], FROM_RIGHT | j as u32);
            j += 1;
        }
    }
}

#[inline(never)]
fn find_large(shape: &Shape, y: Sym) -> Option<u32> {
    if shape.n > 48 {
        let names = unsafe { std::slice::from_raw_parts(shape.names, shape.n as usize) };
        return names.binary_search(&y).ok().map(|slot| slot as u32);
    }
    let mut first = 0;
    while first < shape.n {
        let found = unsafe { eq8(&*(shape.names.add(first as usize) as *const [u32; 8]), y) };
        if found != 0 {
            return Some(first + found.trailing_zeros());
        }
        first += 8;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_each_name_and_no_other() {
        let mut shapes = Shapes::new();
        for n in [0u32, 1, 7, 8, 9, 16, 47, 48, 49, 50, 1000] {
            let names: Vec<Sym> = (0..n).map(|i| i * 2 + 1).collect();
            let shape = shapes.intern(&names);
            assert_eq!(shapes.names(shape).as_ptr().addr() % 32, 0);
            for i in 0..n {
                assert_eq!(shapes.find(shape, i * 2 + 1), Some(i));
                assert_eq!(shapes.find(shape, i * 2), None);
            }
            assert_eq!(shapes.find(shape, n * 2 + 2), None);
            assert_eq!(shapes.intern(&names), shape);
        }
    }

    #[test]
    fn same_names_have_one_number_when_the_table_grows() {
        let mut shapes = Shapes::new();
        let numbers: Vec<ShapeId> = (0..50_000).map(|i| shapes.intern(&[i, i + 1])).collect();
        for (i, &number) in numbers.iter().enumerate() {
            assert_eq!(shapes.intern(&[i as u32, i as u32 + 1]), number);
        }
    }

    #[test]
    fn plan_takes_the_right_side() {
        let mut shapes = Shapes::new();
        let (a, b) = (shapes.intern(&[1, 3, 5]), shapes.intern(&[3, 4]));
        let plan = shapes.merge(a, b);
        let (shape, entries) = shapes.plan(plan);
        assert_eq!(entries, [0, FROM_RIGHT, FROM_RIGHT | 1, 2]);
        assert_eq!(shapes.names(shape), [1, 3, 4, 5]);
        assert_eq!(shapes.union(a, b), shape);
        assert_eq!(shapes.merge(a, b), plan);
    }

    #[test]
    fn order_is_by_bytes() {
        let mut syms = Syms::new();
        let mut shapes = Shapes::new();
        let mut names: Vec<Sym> = ["zz", "b", "ab", "a", "_"].iter().map(|name| syms.intern(name.as_bytes())).collect();
        names.sort_unstable();
        let shape = shapes.intern(&names);
        let sorted: Vec<&[u8]> = shapes.order(shape, &syms).iter().map(|&i| syms.text(names[i as usize])).collect();
        assert_eq!(sorted, [&b"_"[..], b"a", b"ab", b"b", b"zz"]);
    }
}
