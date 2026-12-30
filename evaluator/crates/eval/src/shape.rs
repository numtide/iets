//! Shapes: the sorted names of a set, shared by all sets that have them.
//!
//! The same shape number means the same names, and the other way round. Name arrays never move, start at a multiple of
//! 32 bytes, and are filled up with `NONE` to whole lanes of 8.
//!
//! A program can make a new shape in each round of a loop, so a collection frees those that nothing has (`free_unused`). Their
//! numbers never come again: a cache that still has one finds nothing with it.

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
    /// The slots in the byte order of the names, or null.
    order: *mut u32,
}

impl Shape {
    /// What a number has whose shape is gone.
    const GONE: Shape = Shape { names: std::ptr::null(), n: 0, hash: 0, order: std::ptr::null_mut() };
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
struct Lane {
    _words: [u32; 8],
}

type Chunk = Table<Lane>;

const CHUNK_LANES: usize = 1 << 15;
/// So many free chunks stay for new arrays.
const SPARE_CHUNKS: usize = 32;
/// The smallest part of a chunk that goes back to the system.
const PAGE: usize = 1 << 16;

fn lanes_of(words: usize) -> usize {
    words.div_ceil(8).max(1)
}

/// Arrays that never move. Those of all threads lie in one list, but for the chunk that a thread fills now.
#[derive(Default)]
struct Chunks {
    full: Vec<Chunk>,
    spare: Vec<Chunk>,
}

impl Chunks {
    /// A chunk with this much room in the place of a full one.
    fn next(&mut self, full: Chunk, lanes: usize) -> Chunk {
        self.add_full(full);
        match self.spare.pop() {
            Some(chunk) if chunk.free() >= lanes => chunk,
            _ => Table::growing(CHUNK_LANES.max(lanes)),
        }
    }

    fn add_full(&mut self, chunk: Chunk) {
        if chunk.len() > 0 {
            self.full.push(chunk);
        }
    }

    /// Frees all arrays but these, each given by its start and its number of words. The chunks that threads fill now stay as they are.
    fn keep(&mut self, arrays: impl Iterator<Item = (*const u32, usize)>) {
        self.full.sort_unstable_by_key(|chunk| chunk.start().addr());
        let pages = |chunk: &Chunk| chunk.bytes().div_ceil(PAGE);
        let mut used: Vec<Vec<bool>> = self.full.iter().map(|chunk| vec![false; pages(chunk)]).collect();
        for (start, words) in arrays {
            let place = self.full.partition_point(|chunk| chunk.start().addr() <= start.addr());
            let Some(place) = place.checked_sub(1) else { continue };
            let first = start.addr() - self.full[place].start().addr();
            if first < self.full[place].bytes() {
                let last = first + lanes_of(words) * size_of::<Lane>() - 1;
                used[place][first / PAGE..=last / PAGE].fill(true);
            }
        }
        const LANES: usize = PAGE / size_of::<Lane>();
        for (mut chunk, used) in std::mem::take(&mut self.full).into_iter().zip(used) {
            if !used.contains(&true) {
                if chunk.room() == CHUNK_LANES && self.spare.len() < SPARE_CHUNKS {
                    chunk.truncate(0);
                    self.spare.push(chunk);
                }
                continue;
            }
            for (page, _) in used.iter().enumerate().filter(|page| !page.1) {
                chunk.free_part(page * LANES..((page + 1) * LANES).min(chunk.len() as usize));
            }
            self.full.push(chunk);
        }
    }

    fn bytes(&self) -> usize {
        self.full.iter().map(Chunk::bytes).sum()
    }
}

/// The chunk that a thread fills now.
#[derive(Default)]
struct Arena(Chunk);

impl Arena {
    fn add(&mut self, all: &mut Shared<All>, words: &[u32]) -> *const u32 {
        let lanes = lanes_of(words.len());
        if self.0.free() < lanes {
            let _lock = all.lock();
            self.0 = all.chunks.next(std::mem::take(&mut self.0), lanes);
        }
        let first = self.0.add_room(lanes);
        unsafe {
            first.add(lanes - 1).write(Lane { _words: [NONE; 8] });
            std::ptr::copy_nonoverlapping(words.as_ptr(), first as *mut u32, words.len());
        }
        first as *const u32
    }
}

/// The answer of a search: `pair(shape, name)`, and the slot or `NONE`.
#[derive(Clone, Copy)]
struct Recent {
    key: u64,
    slot: u32,
}

const RECENT: usize = 4096;
const MET: usize = 2048;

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
    /// Pairs of shapes that `merge` got.
    met: Box<[u64; MET]>,
    /// The arrays that this thread adds: names, their orders, and the runs of plans.
    arena: Arena,
    all: Shared<All>,
}

struct All {
    shapes: Table<Shape>,
    /// The shapes by their names.
    index: Numbers,
    plans: Table<Plan>,
    plan_of: NumberMap,
    /// The plan of a shape without the names of a list.
    removal_of: NumberMap,
    /// Shapes and lists that met once.
    removed: Vec<u64>,
    /// The shapes of the layers of an overlay, and the shape with all their names.
    union_of: HashMap<Box<[ShapeId]>, ShapeId>,
    chunks: Chunks,
    /// The shapes that were in use when `free_unused` came the last time, and how many numbers there were.
    kept: Vec<ShapeId>,
    settled: u32,
    /// About the memory that shapes and plans need, and what it was after `free_unused`.
    bytes: usize,
    settled_bytes: usize,
}

/// What a shape or a plan needs in the tables that find it.
const ENTRY: usize = 48;
const INDEX: usize = if cfg!(miri) { 1 << 4 } else { 1 << 16 };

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
            shapes: Table::shared(WHAT, 1 << 28, 1 << 15),
            index: Numbers::small(INDEX),
            plans: Table::shared(WHAT, 1 << 26, 1 << 13),
            plan_of: NumberMap::small(1 << 14),
            removal_of: NumberMap::small(1 << 10),
            removed: vec![u64::MAX; 1 << 10],
            union_of: HashMap::default(),
            chunks: Chunks::default(),
            kept: Vec::new(),
            settled: 0,
            bytes: 0,
            settled_bytes: 0,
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
        Shapes {
            recent: no_searches(),
            origins: Vec::new(),
            met: Box::new([u64::MAX; MET]),
            arena: Arena::default(),
            all,
        }
    }

    pub fn len(&self) -> usize {
        let _lock = self.all.lock();
        self.all.shapes.len() as usize
    }

    /// The memory for names and plans, without the names from helpers that did not end.
    pub fn bytes(&self) -> usize {
        let _lock = self.all.lock();
        self.arena.0.bytes() + self.all.chunks.bytes() + self.all.shapes.bytes() + self.all.plans.bytes()
    }

    /// About the memory of all that `free_unused` can free, and how much of it is new since the last time.
    pub(crate) fn bytes_made(&self) -> (usize, usize) {
        let _lock = self.all.lock();
        (self.all.bytes, self.all.bytes - self.all.settled_bytes)
    }

    /// Frees all shapes but these, and all plans. No other thread runs now, and each one calls `forget_plans` before it goes on.
    /// In a test, the entries of the others change, so that a use of them does not go well.
    pub(crate) fn free_unused(&mut self, is_test: bool, is_used: impl Fn(ShapeId) -> bool) {
        let all = &mut *self.all;
        let count = all.shapes.len();
        let known = std::mem::take(&mut all.kept);
        let is_kept = |&shape: &ShapeId| shape == EMPTY || is_used(shape);
        all.kept = known.into_iter().chain(all.settled..count).filter(is_kept).collect();
        let shapes = &mut all.shapes;
        let arrays = all.kept.iter().flat_map(|&shape| {
            let Shape { names, n, order, .. } = shapes.get(shape);
            let order = (!order.is_null()).then_some((order as *const u32, n as usize));
            [Some((names, n as usize)), order].into_iter().flatten()
        });
        all.bytes =
            all.kept.len() * ENTRY + arrays.clone().map(|array| lanes_of(array.1) * size_of::<Lane>()).sum::<usize>();
        all.chunks.keep(arrays);
        let mut first = 0;
        for next in all.kept.iter().copied().chain([count]) {
            if is_test {
                (first.max(all.settled)..next).for_each(|gone| shapes.set(gone, Shape::GONE));
            }
            shapes.free_part(first as usize..next as usize);
            first = next + 1;
        }
        (all.settled, all.settled_bytes) = (count, all.bytes);
        all.index.restart(INDEX, &all.kept, |shape| shapes.get(shape).hash);
        all.union_of = HashMap::default();
        all.plan_of = NumberMap::new(1 << 14);
        all.plans.free_after(0);
        self.forget_lists();
        self.forget_plans();
    }

    /// Forgets what this thread knows about the plans, because their numbers get another meaning.
    pub(crate) fn forget_plans(&mut self) {
        self.origins = Vec::new();
    }

    /// The memory of the tables to find them.
    pub fn index_bytes(&self) -> usize {
        let _lock = self.all.lock();
        let all = &*self.all;
        let unions = all.union_of.keys().map(|shapes| shapes.len() * 4 + size_of::<(Box<[ShapeId]>, ShapeId)>());
        all.index.bytes() + all.plan_of.bytes() + unions.sum::<usize>()
    }

    #[inline(always)]
    pub fn shape(&self, s: ShapeId) -> &Shape {
        let shape = &self.all.shapes[s as usize];
        debug_assert!(!shape.names.is_null(), "the shape {s} is gone");
        shape
    }

    /// The number of names.
    #[inline(always)]
    pub fn size(&self, s: ShapeId) -> u32 {
        self.shape(s).n
    }

    #[inline(always)]
    pub fn names(&self, s: ShapeId) -> &[Sym] {
        unsafe { names_of(self.shape(s)) }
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
        let names = self.arena.add(&mut self.all, sorted);
        let _lock = self.all.lock();
        let slot = match par::look_again(slot, || self.look(sorted, hash)) {
            Ok(shape) => return shape,
            Err(slot) => slot,
        };
        let all = &mut *self.all;
        let number = all.shapes.push(Shape { names, n: sorted.len() as u32, hash, order: std::ptr::null_mut() });
        all.bytes += lanes_of(sorted.len()) * size_of::<Lane>() + ENTRY;
        all.index.add(slot, number, |shape| all.shapes.get(shape).hash);
        number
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
        if self.order_of(s).is_null() {
            self.sort_names(s, y);
        }
    }

    /// Where the order of a shape starts, or null.
    #[inline(always)]
    fn order_of(&self, s: ShapeId) -> *const u32 {
        // SAFETY: another thread can make the order now.
        unsafe { par::read_address(&raw const self.shape(s).order) }
    }

    /// The names, and the slots in byte order of the names. Somebody must have called `order` for this shape.
    pub fn ordered(&self, s: ShapeId) -> (&[Sym], &[u32]) {
        let order = self.order_of(s);
        assert!(!order.is_null());
        // SAFETY: there is a slot for each name.
        (self.names(s), unsafe { std::slice::from_raw_parts(order, self.size(s) as usize) })
    }

    /// The k-th name in byte order, and its slot. Somebody must have called `order` for this shape.
    #[inline(always)]
    pub fn nth_by_name(&self, s: ShapeId, k: u32) -> (Sym, u32) {
        let (names, order) = self.ordered(s);
        let slot = order[k as usize];
        (names[slot as usize], slot)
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
        let first = self.arena.add(&mut self.all, &order) as *mut u32;
        let _lock = self.all.lock();
        self.all.bytes += lanes_of(order.len()) * size_of::<Lane>();
        // SAFETY: a field of the shape. A reader that sees the place finds the order.
        unsafe { par::publish_address(&raw mut self.all.shapes[s as usize].order, first) };
    }

    /// The shape of `a // b`, and how to make this set. The pair has no plan. It gets one if `keeps_plan` holds, or if it comes for
    /// the second time: in a loop, the names can be new in each round.
    #[inline(never)]
    pub(crate) fn merge(&mut self, (a, b): (ShapeId, ShapeId), keeps_plan: bool, runs: &mut Vec<Run>) -> ShapeId {
        assert!(self.size(a).max(self.size(b)) <= Run::MAX_NAMES);
        let (a_names, b_names) = (self.names(a), self.names(b));
        let mut names = Vec::with_capacity(a_names.len() + b_names.len());
        runs.clear();
        merge_names(a_names, b_names, |part, right, first| {
            names.extend_from_slice(part);
            match runs.last_mut() {
                Some(last) if last.is_right() == right => last.0 += (part.len() as u32) << 16,
                _ => runs.push(Run::new(right, first as u32, part.len() as u32)),
            }
        });
        let shape = self.intern(&names);
        let was_here = std::mem::replace(&mut self.met[recent_at(a, b) % MET], pair(a, b)) == pair(a, b);
        if was_here || keeps_plan {
            self.keep_plan(a, b, shape, runs);
        }
        shape
    }

    #[cfg(test)]
    pub fn plan_count(&self) -> usize {
        self.all.plans.len() as usize
    }

    /// Whether each pair of shapes gets a plan. It is quick if the pair comes again, but it needs more memory than the shapes. So
    /// a program with a small heap has few of them.
    pub(crate) fn has_few_plans(&self, heap_bytes: usize) -> bool {
        const LEAST: usize = 1 << 13;
        const BYTES: usize = 128;
        let _lock = self.all.lock();
        self.all.plans.len() as usize <= LEAST.max(heap_bytes / 16 / BYTES)
    }

    fn keep_plan(&mut self, a: ShapeId, b: ShapeId, shape: ShapeId, runs: &[Run]) {
        let plan = self.new_plan(shape, runs);
        let _lock = self.all.lock();
        if self.known_plan(a, b).is_none() {
            self.all.bytes += lanes_of(runs.len()) * size_of::<Lane>() + ENTRY;
            let plan = self.all.plans.push(plan);
            self.all.plan_of.insert(pair(a, b), plan);
        }
    }

    fn new_plan(&mut self, shape: ShapeId, runs: &[Run]) -> Plan {
        let words: Vec<u32> = runs.iter().map(|run| run.0).collect();
        let size = self.size(shape);
        Plan { runs: self.arena.add(&mut self.all, &words) as *const Run, run_count: words.len() as u32, size, shape }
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
            self.all.bytes += lanes_of(runs.len()) * size_of::<Lane>() + ENTRY;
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
        self.all.bytes += shapes.len() * 4 + ENTRY;
        self.all.union_of.insert(shapes.into(), shape);
        shape
    }
}

impl Drop for Shapes {
    /// The shapes of this thread stay until the end of all threads.
    fn drop(&mut self) {
        let _lock = self.all.lock();
        let chunk = std::mem::take(&mut self.arena.0);
        self.all.chunks.add_full(chunk);
    }
}

/// # Safety
/// The shape is not gone.
#[inline(always)]
unsafe fn names_of(shape: &Shape) -> &'static [Sym] {
    unsafe { std::slice::from_raw_parts(shape.names, shape.n as usize) }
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

    /// A pair that comes one time needs only its shape.
    fn plan_of(shapes: &mut Shapes, a: ShapeId, b: ShapeId) -> PlanId {
        let mut runs = Vec::new();
        let shape = shapes.merge((a, b), false, &mut runs);
        assert!(shapes.known_plan(a, b).is_none());
        assert_eq!(shapes.merge((a, b), false, &mut runs), shape);
        shapes.known_plan(a, b).expect("a plan after the second time")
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

    /// The shapes that stay lie in all parts of the chunks, and some of them are larger than a chunk.
    #[test]
    fn unused_shapes_go_away() {
        const LONG: u32 = if cfg!(miri) { 0 } else { 300_000 };
        let mut syms = Syms::new();
        let mut shapes = Shapes::new();
        let texts: Vec<Sym> = (0..MANY + 2).map(|i| syms.intern(format!("name{i}").as_bytes())).collect();
        let first = texts.iter().copied().min().expect("a name");
        let long: Vec<Sym> = (first..first + LONG.min(MANY)).collect();
        for round in 0..3 {
            let numbers: Vec<ShapeId> = (0..MANY).map(|i| shapes.intern(&[first + i, first + i + 1])).collect();
            let large = shapes.intern(&long);
            let single = shapes.intern(&[first + round]);
            let is_kept = |shape: ShapeId| shape % 1000 == round || shape == large || shape == single;
            plan_of(&mut shapes, numbers[0], numbers[7]);
            let order = numbers.iter().position(|&shape| is_kept(shape)).expect("one that stays");
            let read_order = |shapes: &Shapes| {
                let order = shapes.order_of(numbers[order]);
                (!order.is_null()).then(|| unsafe { [*order, *order.add(1)] })
            };
            shapes.order(numbers[order], &syms);
            let expected = read_order(&shapes);
            assert!(expected.is_some());
            let (all, count) = (shapes.bytes_made(), shapes.len());
            shapes.free_unused(round != 0, is_kept);
            let (after, new) = shapes.bytes_made();
            assert!(after < all.0 / 10 + long.len() * 8 && new == 0, "{all:?} {after} {new}");
            for (i, &number) in numbers.iter().enumerate() {
                let names = [first + i as u32, first + i as u32 + 1];
                let is_known = shapes.look(&names, hash_names(&names)).is_ok();
                assert_eq!(is_known, is_kept(number), "{number}");
                if is_known {
                    assert_eq!((shapes.intern(&names), shapes.names(number)), (number, &names[..]));
                }
            }
            assert_eq!(
                (shapes.intern(&long), shapes.intern(&[first + round]), shapes.names(large)),
                (large, single, &long[..])
            );
            assert_eq!(read_order(&shapes), expected);
            let again = shapes.intern(&[first + 5, first + 6]);
            assert!(is_kept(numbers[5]) || again as usize >= count, "a number has one meaning");
            let plan = plan_of(&mut shapes, again, single);
            assert_eq!(shapes.names(shapes.plan(plan).0).len(), if round == 5 || round == 6 { 2 } else { 3 });
        }
    }

    #[test]
    fn plan_takes_the_right_side() {
        let mut shapes = Shapes::new();
        let (a, b) = (shapes.intern(&[1, 3, 5]), shapes.intern(&[3, 4]));
        let plan = plan_of(&mut shapes, a, b);
        let (shape, runs) = shapes.plan(plan);
        let runs: Vec<_> = runs.iter().map(|run| (run.is_right(), run.first(), run.count())).collect();
        assert_eq!(runs, [(false, 0, 1), (true, 0, 2), (false, 2, 1)]);
        assert_eq!(shapes.names(shape), [1, 3, 4, 5]);
        assert_eq!(shapes.union(&[a, b]), shape);
        assert_eq!(shapes.union(&[b, a, b]), shape);
        assert_eq!(shapes.known_plan(a, b), Some(plan));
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
