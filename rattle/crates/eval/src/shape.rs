//! Shapes: the sorted names of a set, shared by all sets that have them.
//!
//! The same shape number means the same names, and the other way round. Name arrays never move, start at a multiple of
//! 32 bytes, and are filled up with `NONE` to whole lanes of 8.

use std::collections::HashMap;

use crate::lanes::eq8;
use crate::sym::Syms;
use crate::table::{NumberMap, pair};
use crate::word::{NONE, OriginId, ShapeId, Sym, Word};

pub type PlanId = u32;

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

/// Slots that follow each other in the result of `a // b` and in one of its sides: `first | count << 16`, and `FROM_RIGHT`
/// for the side `b`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub struct Run(u32);

const FROM_RIGHT: u32 = 1 << 31;

impl Run {
    /// Each side of a plan has at most this many names.
    pub const MAX_NAMES: u32 = 0x7FFF;

    fn new(right: bool, first: u32, count: u32) -> Run {
        Run(first | count << 16 | if right { FROM_RIGHT } else { 0 })
    }

    #[inline(always)]
    pub fn is_right(self) -> bool {
        self.0 & FROM_RIGHT != 0
    }

    #[inline(always)]
    pub fn first(self) -> usize {
        (self.0 & 0xFFFF) as usize
    }

    #[inline(always)]
    pub fn count(self) -> usize {
        (self.0 >> 16 & 0x7FFF) as usize
    }
}

/// How to make `a // b` for two shapes.
pub struct Plan {
    runs: *const Run,
    run_count: u32,
    /// The number of names of the result.
    pub size: u32,
    pub shape: ShapeId,
    /// The last two origins that met here, and the origin of their result.
    pub origins: (OriginId, OriginId, OriginId),
}

impl Plan {
    #[inline(always)]
    pub fn runs(&self) -> &[Run] {
        unsafe { std::slice::from_raw_parts(self.runs, self.run_count as usize) }
    }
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

impl Arena {
    fn bytes(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.len() * size_of::<Lane>()).sum()
    }
}

/// The answer of a search: `pair(shape, name)`, and the slot or `NONE`.
#[derive(Clone, Copy)]
struct Recent {
    key: u64,
    slot: u32,
}

const RECENT: usize = 4096;

#[inline(always)]
fn recent_at(s: ShapeId, y: Sym) -> usize {
    let mixed = (s as usize).wrapping_mul(0x9E37_79B1) ^ (y as usize).wrapping_mul(0x85EB_CA77);
    (mixed >> 8) % RECENT
}

pub struct Shapes {
    shapes: Vec<Shape>,
    /// Shape number + 1, or 0.
    slots: Vec<u32>,
    orders: Vec<u32>,
    plans: Vec<Plan>,
    plan_of: NumberMap,
    /// The plan of a shape without the names of a list.
    removal_of: NumberMap,
    /// Shapes and lists that met once.
    removed: Vec<u64>,
    /// The shapes of the layers of an overlay, and the shape with all their names.
    union_of: HashMap<Box<[ShapeId]>, ShapeId>,
    /// The shape with only this name.
    single: NumberMap,
    /// The last searches.
    recent: Box<[Recent; RECENT]>,
    arena: Arena,
}

fn hash_names(names: &[Sym]) -> u32 {
    let mut state = names.len() as u64;
    let mut add = |word: u64| {
        state = (state.rotate_left(29) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    };
    let (pairs, rest) = names.as_chunks::<2>();
    pairs.iter().for_each(|&[a, b]| add(pair(a, b)));
    rest.iter().for_each(|&name| add(name as u64));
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
            slots: vec![0; if cfg!(miri) { 1 << 4 } else { 1 << 16 }],
            orders: Vec::new(),
            plans: Vec::with_capacity(1 << 13),
            plan_of: NumberMap::new(1 << 14),
            removal_of: NumberMap::new(1 << 10),
            removed: vec![u64::MAX; 1 << 10],
            union_of: HashMap::new(),
            single: NumberMap::new(1 << 12),
            recent: Box::new([Recent { key: u64::MAX, slot: NONE }; RECENT]),
            arena: Arena { chunks: Vec::new() },
        };
        shapes.intern(&[]);
        shapes
    }

    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    /// The memory for names and plans.
    pub fn bytes(&self) -> usize {
        self.arena.bytes() + self.shapes.len() * size_of::<Shape>() + self.plans.len() * size_of::<Plan>()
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

    /// The slot of a name, or `NONE`, if this is one of the last searches.
    #[inline(always)]
    pub(crate) fn recent(&self, s: ShapeId, y: Sym) -> Option<u32> {
        let recent = &self.recent[recent_at(s, y)];
        if recent.key == pair(s, y) { Some(recent.slot) } else { None }
    }

    /// As `find`, but it remembers the answer.
    #[inline(always)]
    pub(crate) fn find_again(&mut self, s: ShapeId, y: Sym) -> Option<u32> {
        let slot = match self.recent(s, y) {
            Some(slot) => slot,
            None => {
                let slot = self.find(s, y).unwrap_or(NONE);
                self.recent[recent_at(s, y)] = Recent { key: pair(s, y), slot };
                slot
            }
        };
        if slot == NONE { None } else { Some(slot) }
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
    pub fn merge(&mut self, a: ShapeId, b: ShapeId) -> PlanId {
        match self.known_plan(a, b) {
            Some(plan) => plan,
            None => self.make_plan(a, b),
        }
    }

    #[inline(never)]
    fn make_plan(&mut self, a: ShapeId, b: ShapeId) -> PlanId {
        assert!(self.size(a).max(self.size(b)) <= Run::MAX_NAMES);
        let (a_names, b_names) = (self.names(a), self.names(b));
        let mut names = Vec::with_capacity(a_names.len() + b_names.len());
        let mut runs: Vec<Run> = Vec::with_capacity(8);
        merge_names(a_names, b_names, |part, right, first| {
            names.extend_from_slice(part);
            match runs.last_mut() {
                Some(last) if last.is_right() == right => last.0 += (part.len() as u32) << 16,
                _ => runs.push(Run::new(right, first as u32, part.len() as u32)),
            }
        });
        let shape = self.intern(&names);
        let plan = self.add_plan(shape, &runs);
        self.plan_of.insert(pair(a, b), plan);
        plan
    }

    fn add_plan(&mut self, shape: ShapeId, runs: &[Run]) -> PlanId {
        let words: Vec<u32> = runs.iter().map(|run| run.0).collect();
        self.plans.push(Plan {
            runs: self.arena.add(&words) as *const Run,
            run_count: words.len() as u32,
            size: self.size(shape),
            shape,
            origins: (0, 0, 0),
        });
        self.plans.len() as u32 - 1
    }

    /// The shape without the names at some slots, which are in ascending order. `runs` gets the slots that stay.
    pub(crate) fn without(
        &mut self,
        s: ShapeId,
        removed: &[u32],
        names: &mut Vec<Sym>,
        runs: &mut Vec<Run>,
    ) -> ShapeId {
        names.clear();
        runs.clear();
        let all = self.names(s);
        let mut first = 0;
        for end in removed.iter().copied().chain([all.len() as u32]) {
            if first < end {
                names.extend_from_slice(&all[first as usize..end as usize]);
                runs.push(Run(first | (end - first) << 16));
            }
            first = end + 1;
        }
        self.intern(names)
    }

    /// The plan for a set with this shape without the names of a list, if they met before.
    #[inline(always)]
    pub(crate) fn known_removal(&self, s: ShapeId, list: Word) -> Option<PlanId> {
        self.removal_of.get(pair(s, list))
    }

    /// Keeps a plan if this shape and this list meet for the second time. Most lists are new each time.
    pub(crate) fn keep_removal(&mut self, s: ShapeId, list: Word, shape: ShapeId, runs: &[Run]) {
        let at = recent_at(s, list) % self.removed.len();
        if self.removed[at] != pair(s, list) {
            self.removed[at] = pair(s, list);
            return;
        }
        let plan = self.add_plan(shape, runs);
        self.removal_of.insert(pair(s, list), plan);
    }

    /// The plan for `a // b`, if this pair met before.
    #[inline(always)]
    pub fn known_plan(&self, a: ShapeId, b: ShapeId) -> Option<PlanId> {
        self.plan_of.get(pair(a, b))
    }

    /// The shape and the slots of `a // b`.
    pub fn plan(&self, p: PlanId) -> (ShapeId, &[Run]) {
        let plan = &self.plans[p as usize];
        (plan.shape, plan.runs())
    }

    #[inline(always)]
    pub(crate) fn plan_mut(&mut self, p: PlanId) -> &mut Plan {
        &mut self.plans[p as usize]
    }

    /// The shape with the names of all these shapes. It is for large sets, which get no plan.
    pub fn union(&mut self, shapes: &[ShapeId]) -> ShapeId {
        if let Some(&shape) = self.union_of.get(shapes) {
            return shape;
        }
        let mut parts: Vec<Vec<Sym>> = shapes.iter().map(|&shape| self.names(shape).to_vec()).collect();
        // The shortest lists are at the end, and meet first.
        parts.sort_by_key(|part| std::cmp::Reverse(part.len()));
        while parts.len() > 1 {
            let (a, b) = (parts.pop().unwrap(), parts.pop().unwrap());
            let both = union_of_names(&a, &b);
            let place = parts.partition_point(|part| part.len() > both.len());
            parts.insert(place, both);
        }
        let shape = self.intern(&parts[0]);
        self.union_of.insert(shapes.into(), shape);
        shape
    }
}

/// The names of two sorted lists.
fn union_of_names(a: &[Sym], b: &[Sym]) -> Vec<Sym> {
    let mut both = Vec::with_capacity(a.len() + b.len());
    merge_names(a, b, |names, _, _| both.extend_from_slice(names));
    both
}

/// Gives the names of two sorted lists in order: a part of one list, whether it is the right one, and the slot of its first
/// name. The right list gives a name that both have. Names of one file have numbers that follow each other, so the parts
/// are long.
fn merge_names(a: &[Sym], b: &[Sym], mut each: impl FnMut(&[Sym], bool, usize)) {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let end = i + count_below(&a[i..], b[j]);
        if i < end {
            each(&a[i..end], false, i);
            i = end;
        }
        let same = a[i..].iter().zip(&b[j..]).take_while(|(x, y)| x == y).count();
        i += same;
        let more = if i < a.len() { count_below(&b[j + same..], a[i]) } else { b.len() - j - same };
        let end = j + same + more;
        if j < end {
            each(&b[j..end], true, j);
            j = end;
        }
    }
    if i < a.len() {
        each(&a[i..], false, i);
    }
    if j < b.len() {
        each(&b[j..], true, j);
    }
}

/// How many names of a sorted list are below `limit`. It is fast for a small number.
#[inline(always)]
fn count_below(names: &[Sym], limit: Sym) -> usize {
    let mut end = 1;
    while end <= names.len() && names[end - 1] < limit {
        end *= 2;
    }
    let first = end / 2;
    first + names[first..names.len().min(end)].partition_point(|&name| name < limit)
}

#[inline(never)]
fn find_large(shape: &Shape, y: Sym) -> Option<u32> {
    let lanes = shape.names as *const [Sym; 8];
    let mut count = shape.n.div_ceil(8) as usize;
    // SAFETY: `count` lanes start at `lanes`, and `first` and the `count` lanes after it stay in this range.
    unsafe {
        let mut first = lanes;
        if count <= 6 {
            let end = lanes.add(count);
            while first != end {
                let equal = eq8(&*first, y);
                if equal != 0 {
                    return Some((first.addr() - lanes.addr()) as u32 / 4 + equal.trailing_zeros());
                }
                first = first.add(1);
            }
            return None;
        }
        // The first lane whose last name is not below `y`. The last lane ends with `NONE` or the largest name.
        while count > 1 {
            let half = count / 2;
            let next = first.add(half);
            if (*next.sub(1))[7] < y {
                first = next;
            }
            count -= half;
        }
        let equal = eq8(&*first, y);
        if equal != 0 { Some((first.addr() - lanes.addr()) as u32 / 4 + equal.trailing_zeros()) } else { None }
    }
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

    const MANY: u32 = if cfg!(miri) { 500 } else { 50_000 };

    #[test]
    fn same_names_have_one_number_when_the_table_grows() {
        let mut shapes = Shapes::new();
        let numbers: Vec<ShapeId> = (0..MANY).map(|i| shapes.intern(&[i, i + 1])).collect();
        for (i, &number) in numbers.iter().enumerate() {
            assert_eq!(shapes.intern(&[i as u32, i as u32 + 1]), number);
        }
    }

    #[test]
    fn plan_takes_the_right_side() {
        let mut shapes = Shapes::new();
        let (a, b) = (shapes.intern(&[1, 3, 5]), shapes.intern(&[3, 4]));
        let plan = shapes.merge(a, b);
        let (shape, runs) = shapes.plan(plan);
        let runs: Vec<_> = runs.iter().map(|run| (run.is_right(), run.first(), run.count())).collect();
        assert_eq!(runs, [(false, 0, 1), (true, 0, 2), (false, 2, 1)]);
        assert_eq!(shapes.names(shape), [1, 3, 4, 5]);
        assert_eq!(shapes.union(&[a, b]), shape);
        assert_eq!(shapes.union(&[b, a, b]), shape);
        assert_eq!(shapes.merge(a, b), plan);
    }

    #[test]
    fn union_of_a_short_and_a_long_list() {
        let long: Vec<Sym> = (0..100).map(|i| i * 3 + 10).collect();
        for short in [&[][..], &[1], &[10], &[13, 14, 15, 16], &[307, 308, 400], &[1, 2, 100, 101, 102, 307]] {
            let mut expected: Vec<Sym> = long.iter().chain(short).copied().collect();
            expected.sort_unstable();
            expected.dedup();
            assert_eq!(union_of_names(short, &long), expected);
        }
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
