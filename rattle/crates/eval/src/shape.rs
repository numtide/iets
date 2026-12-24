//! Shapes: the sorted names of a set, shared by all sets that have them.
//!
//! The same shape number means the same names, and the other way round. Name arrays never move, start at a multiple of
//! 32 bytes, and are filled up with `NONE` to whole lanes of 8.

use crate::lanes::eq8;
use crate::maps::HashMap;
use crate::par::{self, Shared};
use crate::sym::Syms;
use crate::table::{NumberMap, Numbers, Table, pair};
use crate::word::{NONE, OriginId, ShapeId, Sym, Word};

pub type PlanId = u32;

pub const EMPTY: ShapeId = 0;

#[derive(Clone, Copy)]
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
#[derive(Clone, Copy)]
pub struct Plan {
    runs: *const Run,
    run_count: u32,
    /// The number of names of the result.
    pub size: u32,
    pub shape: ShapeId,
}

/// The last two origins that met in a plan, and the origin of their result.
type Origins = (OriginId, OriginId, OriginId);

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
#[derive(Default)]
struct Arena {
    chunks: Vec<Table<Lane>>,
}

impl Arena {
    #[inline(always)]
    fn add(&mut self, words: &[u32]) -> *const u32 {
        let lanes = words.len().div_ceil(8).max(1);
        if self.chunks.last().is_none_or(|chunk| chunk.free() < lanes) {
            self.chunks.push(Table::growing(CHUNK_LANES.max(lanes)));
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
        unsafe { chunk.start().add(first as usize) as *const u32 }
    }

    fn bytes(&self) -> usize {
        self.chunks.iter().map(Table::bytes).sum()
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
    /// The last searches of this thread.
    recent: Box<[Recent; RECENT]>,
    /// By the numbers of the plans.
    origins: Vec<Origins>,
    /// The names and plans that this thread added.
    arena: Arena,
    all: Shared<All>,
}

struct All {
    shapes: Table<Shape>,
    /// The shapes by their names.
    index: Numbers,
    orders: Table<u32>,
    plans: Table<Plan>,
    plan_of: NumberMap,
    /// The plan of a shape without the names of a list.
    removal_of: NumberMap,
    /// Shapes and lists that met once.
    removed: Vec<u64>,
    /// The shapes of the layers of an overlay, and the shape with all their names.
    union_of: HashMap<Box<[ShapeId]>, ShapeId>,
    /// The shape with only this name.
    single: NumberMap,
    /// The arenas of helpers that have ended.
    arenas: Vec<Arena>,
}

fn no_searches() -> Box<[Recent; RECENT]> {
    Box::new([Recent { key: u64::MAX, slot: NONE }; RECENT])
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
        const WHAT: &str = "table of shapes";
        let all = All {
            shapes: Table::shared(WHAT, 1 << 27, 1 << 15),
            index: Numbers::new(if cfg!(miri) { 1 << 4 } else { 1 << 16 }),
            orders: Table::shared(WHAT, 1 << 30, 1 << 12),
            plans: Table::shared(WHAT, 1 << 26, 1 << 13),
            plan_of: NumberMap::new(1 << 14),
            removal_of: NumberMap::new(1 << 10),
            removed: vec![u64::MAX; 1 << 10],
            union_of: HashMap::default(),
            single: NumberMap::new(1 << 12),
            arenas: Vec::new(),
        };
        let mut shapes = Shapes::with(Shared::new(all));
        shapes.intern(&[]);
        shapes
    }

    /// The same shapes for a helper thread.
    pub fn again(&self, helper: u32) -> Shapes {
        Shapes::with(self.all.again(helper))
    }

    fn with(all: Shared<All>) -> Shapes {
        Shapes { recent: no_searches(), origins: Vec::new(), arena: Arena::default(), all }
    }

    pub fn len(&self) -> usize {
        let _lock = self.all.lock();
        self.all.shapes.len() as usize
    }

    /// The memory for names and plans, without the names from helpers that did not end.
    pub fn bytes(&self) -> usize {
        let _lock = self.all.lock();
        let names = self.arena.bytes() + self.all.arenas.iter().map(Arena::bytes).sum::<usize>();
        names + self.all.shapes.bytes() + self.all.plans.bytes()
    }

    /// The memory of the tables to find them.
    pub fn index_bytes(&self) -> usize {
        let _lock = self.all.lock();
        let all = &*self.all;
        let unions = all.union_of.keys().map(|shapes| shapes.len() * 4 + size_of::<(Box<[ShapeId]>, ShapeId)>());
        let lists = all.index.bytes() + all.orders.bytes();
        lists + all.plan_of.bytes() + all.single.bytes() + unions.sum::<usize>()
    }

    #[inline(always)]
    pub fn shape(&self, s: ShapeId) -> &Shape {
        &self.all.shapes[s as usize]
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
        match self.look(sorted, hash) {
            Ok(shape) => shape,
            Err(slot) => self.add(sorted, hash, slot),
        }
    }

    #[inline(always)]
    fn look(&self, sorted: &[Sym], hash: u32) -> Result<ShapeId, usize> {
        self.all.index.find(hash, |shape| self.shape(shape).hash == hash && self.names(shape) == sorted)
    }

    #[cold]
    fn add(&mut self, sorted: &[Sym], hash: u32, slot: usize) -> ShapeId {
        // Not with the lock: these pages can be new. If another thread is faster, this copy is of no use.
        let names = self.arena.add(sorted);
        let _lock = self.all.lock();
        let slot = match par::look_again(slot, || self.look(sorted, hash)) {
            Ok(shape) => return shape,
            Err(slot) => slot,
        };
        let all = &mut *self.all;
        let number = all.shapes.push(Shape { names, n: sorted.len() as u32, hash, order: NONE, pad: 0 });
        all.index.add(slot, number, |shape| all.shapes.get(shape).hash);
        number
    }

    /// The shape with only this name.
    pub fn single(&mut self, y: Sym) -> ShapeId {
        if let Some(shape) = self.all.single.get(y as u64) {
            return shape;
        }
        let _lock = self.all.lock();
        let shape = self.intern(&[y]);
        self.all.single.set(y as u64, shape);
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

    /// `find_again`, but the answer for a small shape is quick to find.
    #[inline(always)]
    pub(crate) fn find_known(&mut self, s: ShapeId, y: Sym) -> Option<u32> {
        if self.size(s) > 8 { self.find_again(s, y) } else { self.find(s, y) }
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

    /// Makes the byte order of the names, for `ordered` and `nth_by_name`.
    pub fn order(&mut self, s: ShapeId, y: &Syms) {
        if self.order_of(s) == NONE {
            self.sort_names(s, y);
        }
    }

    /// Where the order of a shape starts, or `NONE`.
    #[inline(always)]
    fn order_of(&self, s: ShapeId) -> u32 {
        // SAFETY: another thread can make the order now.
        unsafe { par::read(&raw const self.shape(s).order) }
    }

    /// The names, and the slots in byte order of the names. Somebody must have called `order` for this shape.
    pub fn ordered(&self, s: ShapeId) -> (&[Sym], &[u32]) {
        (self.names(s), self.all.orders.part(self.order_of(s), self.size(s)))
    }

    /// The k-th name in byte order, and its slot. Somebody must have called `order` for this shape.
    #[inline(always)]
    pub fn nth_by_name(&self, s: ShapeId, k: u32) -> (Sym, u32) {
        let slot = self.all.orders.get(self.order_of(s) + k);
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
        let order: Vec<u32> = order.iter().map(|entry| entry.2).collect();
        let _lock = self.all.lock();
        let first = self.all.orders.extend(&order);
        // SAFETY: a field of the shape. A reader that sees the place finds the order.
        unsafe { par::publish(&raw mut self.all.shapes[s as usize].order, first) };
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
        let plan = self.new_plan(shape, &runs);
        let _lock = self.all.lock();
        if let Some(plan) = self.known_plan(a, b) {
            return plan;
        }
        let plan = self.all.plans.push(plan);
        self.all.plan_of.insert(pair(a, b), plan);
        plan
    }

    fn new_plan(&mut self, shape: ShapeId, runs: &[Run]) -> Plan {
        let words: Vec<u32> = runs.iter().map(|run| run.0).collect();
        let size = self.size(shape);
        Plan { runs: self.arena.add(&words) as *const Run, run_count: words.len() as u32, size, shape }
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

    /// The words of the lists have changed.
    pub(crate) fn forget_lists(&mut self) {
        self.all.removed.fill(u64::MAX);
        self.all.removal_of = NumberMap::new(1 << 10);
    }

    /// The plan for a set with this shape without the names of a list, if they met before.
    #[inline(always)]
    pub(crate) fn known_removal(&self, s: ShapeId, list: Word) -> Option<PlanId> {
        self.all.removal_of.get(pair(s, list))
    }

    /// Keeps a plan if this shape and this list meet for the second time. Most lists are new each time.
    pub(crate) fn keep_removal(&mut self, s: ShapeId, list: Word, shape: ShapeId, runs: &[Run]) {
        let _lock = self.all.lock();
        let at = recent_at(s, list) % self.all.removed.len();
        if self.all.removed[at] != pair(s, list) {
            self.all.removed[at] = pair(s, list);
        } else if self.known_removal(s, list).is_none() {
            let plan = self.new_plan(shape, runs);
            let plan = self.all.plans.push(plan);
            self.all.removal_of.insert(pair(s, list), plan);
        }
    }

    /// The plan for `a // b`, if this pair met before.
    #[inline(always)]
    pub fn known_plan(&self, a: ShapeId, b: ShapeId) -> Option<PlanId> {
        self.all.plan_of.get(pair(a, b))
    }

    /// The shape and the slots of `a // b`.
    pub fn plan(&self, p: PlanId) -> (ShapeId, &[Run]) {
        let plan = &self.all.plans[p as usize];
        (plan.shape, plan.runs())
    }

    #[inline(always)]
    pub(crate) fn whole_plan(&self, p: PlanId) -> &Plan {
        &self.all.plans[p as usize]
    }

    #[inline(always)]
    pub(crate) fn last_origins(&self, p: PlanId) -> Origins {
        self.origins.get(p as usize).copied().unwrap_or_default()
    }

    pub(crate) fn keep_origins(&mut self, p: PlanId, origins: Origins) {
        let p = p as usize;
        if p >= self.origins.len() {
            self.origins.resize((p + 1).next_power_of_two().max(1 << 12), Origins::default());
        }
        self.origins[p] = origins;
    }

    /// The shape with the names of all these shapes. It is for large sets, which get no plan.
    pub fn union(&mut self, shapes: &[ShapeId]) -> ShapeId {
        let known = {
            let _lock = self.all.lock();
            self.all.union_of.get(shapes).copied()
        };
        if let Some(shape) = known {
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
        let _lock = self.all.lock();
        self.all.union_of.insert(shapes.into(), shape);
        shape
    }
}

impl Drop for Shapes {
    /// The shapes of this thread stay until the end of all threads.
    fn drop(&mut self) {
        let _lock = self.all.lock();
        let arena = std::mem::take(&mut self.arena);
        self.all.arenas.push(arena);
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
        shapes.order(shape, &syms);
        let sorted: Vec<&[u8]> = shapes.ordered(shape).1.iter().map(|&i| syms.text(names[i as usize])).collect();
        assert_eq!(sorted, [&b"_"[..], b"a", b"ab", b"b", b"zz"]);
    }
}
