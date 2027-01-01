//! When a collection comes.
//!
//! Nix has a collector, too. The heap here may need up to 1.3 times the memory of Nix, but not more. The marks show what is live, and
//! `Weight` says what Nix needs for the same values. This gives the size of the heap for the next collection. So a program that
//! keeps most of what it makes has few of them: the same values need three to four times the memory in Nix. The goal is the same for
//! any number of threads. Only the first one has some room for the parts that the helpers have not filled yet.

use super::*;
use crate::sys::Full;

/// Nothing is freed before the heap has so many bytes. An ordinary system needs less, and Nix starts with nearly as much. After
/// the first collection, half of it is enough: one that leaves little also costs little.
pub(crate) const FIRST_GOAL: usize = 512 * MIB;
/// The least memory that the rest of Nix needs, for a heap inside of Nix.
const HOST: usize = 32 * MIB;
/// The tables can grow by so much before a collection comes only for them. An ordinary system needs less.
const LEAST_TABLES: usize = 64 * MIB;
/// How many bytes are made between two looks at the heap, at most and at least.
const MOST_STEP: usize = 32 * MIB;
const LEAST_STEP: usize = MIB;
/// The heap grows by so much, or by a part, between two collections because of the memory.
const LEAST_GROWTH: usize = 8 * MIB;
/// If a collection leaves so much that the heap can only grow by less than this, the next one comes soon.
const POOR: usize = 2;

/// The bytes that Nix needs for something: a value has 16, an attribute 16, and a place in a list or in an `Env` 8.
#[derive(Clone, Copy, Default)]
pub(super) struct Weight(pub usize);

impl Weight {
    /// The largest heap that is good if this is live. The collector of Nix lets its heap become 1.35 times larger than what is
    /// live, or more, and the rest of the process needs 100 MB. `other` is what this process needs outside of its heap.
    pub(super) fn most_heap(self, other: usize) -> usize {
        (self.0 / 4 * 7 + 130_000_000).saturating_sub(other)
    }
}

/// The part of `Collector` for this module.
#[derive(Default)]
pub(super) struct Goal {
    /// The next collection is for a heap with so many bytes.
    pub bytes: usize,
    /// The first record that the last collections could look at, and the goal after each one. The records grow. What the native code
    /// before this record has counts as live, but it is garbage when this code ends. So a goal says nothing about the code around it.
    levels: Vec<(usize, usize)>,
    /// The last collection left so much that the next one comes soon.
    pub is_poor: bool,
    /// What lives in the heap, as far as the marks tell it.
    known: Weight,
    /// How many bytes were live at the last collection of the whole heap.
    pub(super) whole: usize,
    /// The most bytes that the heap had at a collection. The process has needed them already, so the heap may have them again.
    pub(super) highest: usize,
    /// The last collection came in the middle of a large result. What it left is garbage as soon as this result ends.
    is_inside: bool,
    /// Where the heap ended at the last look, and what the tables needed.
    last: EndWords,
    last_tables: usize,
    /// How many bytes of thunks and tables came with each byte of objects, the last time that this was known.
    others: f64,
    /// What the tables needed after the last collection.
    pub tables: usize,
    /// The helpers rest until the threads have made so many bytes since the start, and how long the last rest was. See `rest_helpers`.
    rest_until: usize,
    last_rest: usize,
}

/// The first rest of the helpers ends when the main thread has made so many bytes.
pub(super) const FIRST_REST: usize = 128 * MIB;
/// The longest one. Then the program can have changed.
const MOST_REST: usize = 64 * FIRST_REST;

/// Each heap up to this size is good, and a larger one if at least half of it is live. Nix would need more, but this is enough for few
/// collections, and with helpers the parts of the evaluation that wait in several threads are in its goal, too. With one thread, no
/// other one helps to collect. So a third is enough then, if the last collection was one of the whole heap: else, a part of what
/// counts as live is garbage. A program that keeps more than half of its heap will keep what it makes next, too: each collection
/// reads much and frees little, so a quarter is enough.
const MOST_ABOVE: usize = 1000 * MIB;

impl Goal {
    /// The largest goal after a collection of a heap of `before` bytes that left so many of them.
    pub fn most_after(live: usize, before: usize, is_whole: bool, is_single: bool) -> usize {
        let times = match is_whole {
            true if live > before / 2 => 4,
            true if is_single => 3,
            _ => 2,
        };
        (times * live).max(MOST_ABOVE)
    }

    /// A collection starts with so many bytes in the heap. What the threads took after the goal does not count.
    pub fn note_size(&mut self, bytes: usize) {
        self.highest = self.highest.max(bytes.min(self.bytes));
    }

    /// The goal for a collection that can look at the records from this one on.
    pub fn at(&self, place: usize) -> usize {
        let level = self.levels.iter().rfind(|level| level.0 <= place).or(self.levels.first());
        level.map_or(0, |level| level.1)
    }

    /// The goal outside of all native code.
    pub fn low(&self) -> usize {
        self.at(0)
    }

    pub fn set(&mut self, place: usize, bytes: usize) {
        self.levels.retain(|level| level.0 < place);
        self.levels.push((place, bytes));
        self.bytes = bytes;
    }

    /// How large the heap has to be for a collection that cannot free the first `old` bytes, but reads them, too.
    pub fn least_after(old: usize) -> usize {
        old + (old / 2).max(old.min(FIRST_GOAL / 2))
    }

    /// After a collection of a heap that got so many new bytes. `all` is what the threads have made since the start. A helper that has
    /// to stop in the middle of a cell loses all that it did for it. If that is most of what is new, and if the main thread has used
    /// little of what the helpers made, the next collection only comes earlier because of them. Then the main thread goes on alone for
    /// some time, and each time that this does not help, for twice as long. It does the same without enough memory.
    pub fn rest_helpers(&mut self, all: usize, made: usize, (lost, helped): (usize, usize), is_full: bool) {
        let made = made.min(all.saturating_sub(self.rest_until));
        if made < FIRST_REST / 2 && !is_full {
            return;
        }
        let rests = is_full || lost > made / 2 && helped < made / 16;
        self.last_rest = if rests { (self.last_rest * 2).clamp(FIRST_REST, MOST_REST) } else { 0 };
        self.rest_until = all + self.last_rest;
    }

    pub fn is_resting(&self, all: usize) -> bool {
        all < self.rest_until
    }
}

impl Vm {
    /// At the start of the evaluation.
    pub(crate) fn start_looking(&mut self) {
        if self.collector.is_off {
            self.heap.stop_looking();
            self.look_at_memory();
            return self.par.team.set_room(usize::MAX);
        }
        self.set_goal(0, 0);
        self.look_later();
    }

    /// Without collections, the evaluation can only end before the system ends the process. With several threads, each new part of
    /// the heap asks for that.
    pub(super) fn look_at_memory(&mut self) {
        if self.heap.is_shared() || !sys::has_memory_limit() {
            return;
        }
        if sys::has_to_end(0) {
            sys::exit_memory();
        }
        self.heap.look_after(sys::step_in_memory(MOST_STEP).max(LEAST_STEP), false);
    }

    /// The same for a loop of native code that has words, so no collection can help. The functions that it calls look themselves.
    pub(super) fn look_at_memory_inside(&mut self) {
        let bytes = self.heap.bytes();
        if bytes.abs_diff(self.collector.measured) >= sys::step_in_memory(MOST_STEP).max(LEAST_STEP) {
            self.collector.measured = bytes;
            if sys::has_to_end(0) {
                sys::exit_memory();
            }
        }
    }

    /// Whether a collection has to come only because of the memory. `old` is what lies before the fence. If the heap has too little
    /// that is new, this is no use, and a program that needs nearly all memory would do nothing else.
    pub(super) fn is_memory_full(&self, old: usize) -> bool {
        // Not the end of the heap: this thread has just taken a part, and has not filled it.
        let used = self.heap.bytes();
        let new = used.saturating_sub(old.max(bytes_before(self.collector.settled)));
        let is_part = |part: usize| new >= (used / part).max(LEAST_GROWTH);
        is_part(8) && sys::is_memory(Full::Yes) || is_part(16) && sys::is_memory(Full::Lost)
    }

    /// After a collection because of the memory, or if none is of use.
    pub(super) fn leave_room(&mut self) {
        self.alone(|vm| vm.heap.give_rest_back());
        if sys::has_to_end(0) {
            sys::exit_memory();
        }
    }

    /// The heap for the next collection: one half of the memory that it can have now. Then there is time until the main thread is at
    /// a safe point where a collection is of use.
    fn most_in_memory(&self) -> usize {
        let Some(all) = sys::ask_memory() else { return usize::MAX };
        all.saturating_sub(self.other_bytes()) / 2
    }

    /// The bytes of the process outside of the heap, which are mostly tables.
    pub(super) fn other_bytes(&self) -> usize {
        sys::resident().unwrap_or(0).saturating_sub(self.heap.resident())
    }

    /// Most of what the last collection left lives for a long time. So the next ones only look at what came later, until that
    /// has become much, too. The first part can have some garbage then, but not more than what was live before, or a quarter of
    /// the heap. A large heap grows only after a collection of all of it, because this garbage would count twice in its goal. `all`
    /// is the size of the heap.
    pub(super) fn fence_after_survivors(&self, fence: EndWords, all: usize, is_program: bool) -> EndWords {
        let is_larger = all >= self.collector.goal.highest.max(MOST_ABOVE);
        if self.collector.goal.is_inside && is_program || is_larger {
            return fence;
        }
        let settled = self.collector.settled;
        let is_later = settled.objects >= fence.objects && settled.thunks >= fence.thunks;
        let whole = self.collector.goal.whole;
        let is_good = match self.options.collect_stress {
            0 => bytes_before(settled) <= (whole + whole / 2).max(all / 4),
            _ => self.collector.count % 3 == 1,
        };
        if is_later && is_good { settled } else { fence }
    }

    /// What can lie before a fence at the start of the program.
    pub(super) fn least_old(&self) -> usize {
        self.unused_room().max(MIB)
    }

    /// After a collection that saw this much after the fence, and the records from `place` on. `is_whole` is false after
    /// `fence_after_survivors`. `settled` is the end of the collection before it. For `is_inside`, see `Goal`.
    pub(super) fn set_goal_after(
        &mut self,
        seen: Weight,
        place: usize,
        old: usize,
        settled: usize,
        is_whole: bool,
        is_inside: bool,
    ) {
        let live = bytes_before(self.heap.end_words());
        // What came between this fence and the collection before it counts as garbage, because nobody knows what is live there. If
        // that is wrong, `least_after` keeps the next collection away.
        let known = self.collector.goal.known.0 as f64 * (old as f64 / settled as f64).min(1.0);
        let known = Weight(known as usize + seen.0);
        let most = known.most_heap(self.other_bytes());
        let is_single = self.par.team.width() <= 1;
        let most = most.min(Goal::most_after(live, self.collector.goal.bytes, is_whole, is_single));
        let most = most.max(self.collector.goal.highest).min(self.most_in_memory());
        self.collector.goal.known = known;
        if is_whole && (old < self.collector.goal.whole || old <= self.least_old()) {
            self.collector.goal.whole = live;
        }
        self.collector.goal.is_poor = most < live * POOR && live > FIRST_GOAL / 4;
        self.collector.goal.is_inside = is_inside;
        let most = if is_inside { most.min(par::room_to_end()) } else { most };
        // Nearly nothing came before the fence, so the goal is right for the code around it, too.
        let place = if old <= self.least_old() { 0 } else { place };
        self.set_goal(place, most.max(old + Goal::least_after(live - old)));
    }

    /// About the memory of what a collection can free outside of the heap. Nix needs little for a program that catches many errors,
    /// so they count more. The host has a part of the memory for its errors.
    pub(crate) fn bytes_of_tables(&self) -> usize {
        const ERRORS: usize = 4;
        self.origins.bytes_made().0
            + self.error.bytes_of_kept() * ERRORS
            + self.shapes.bytes_made().0
            + self.slow.bytes_made()
            + self.early.table().bytes_of_texts()
            + if native::host::is_there() { self.host.bytes(2 * ERRORS) } else { 0 }
    }

    /// The part of `bytes_of_tables` that came after the last collection.
    pub(super) fn new_tables(&self) -> usize {
        self.bytes_of_tables().saturating_sub(self.collector.goal.tables)
    }

    /// The next look that is not too far inside frees what it can.
    pub(crate) fn collect_soon(&mut self) {
        self.collector.goal.set(0, 0);
        self.look_at_next_start();
    }

    fn most_new_tables(&self) -> usize {
        // With several threads, the main one takes more of the heap between two looks.
        let least = if par::is_on() { LEAST_TABLES / 4 * 3 } else { LEAST_TABLES };
        (bytes_before(self.collector.settled) / 4 + self.collector.goal.tables / 2).max(least)
    }

    /// The program itself makes no frame, so only this lets it look at the heap.
    pub(crate) fn has_many_tables(&self) -> bool {
        self.new_tables() >= self.most_new_tables()
    }

    /// Whether the heap or the tables are large enough for a collection that can look at the records from `place` on.
    pub(super) fn is_due(&self, place: usize) -> bool {
        let (ends, full, tables) = (self.heap.end_words(), self.collector.full, self.new_tables());
        bytes_before(ends) + tables >= self.collector.goal.at(place)
            || tables >= self.most_new_tables()
            || ends.objects >= full.objects
            || ends.thunks >= full.thunks
    }

    /// The next collection that can look at the records from `place` on is for a heap with so many bytes.
    pub(super) fn set_goal(&mut self, place: usize, bytes: usize) {
        let (ends, rooms) = (self.heap.end_words(), self.heap.rooms());
        let unused = self.unused_room();
        let first = sys::part_of_memory(FIRST_GOAL, 50);
        // The helpers make more until the main thread is at a safe point. That is too much only for a program with garbage.
        let least = match par::is_on() {
            _ if self.collector.count > 0 => first / 2,
            false if native::host::is_there() => first - HOST.min(first),
            false => first,
            true => first + sys::Part::BOTH_STEPS,
        };
        // A thread takes a part of the heap before it fills it.
        let least = least.max(bytes_before(self.collector.settled) + unused);
        let bytes = bytes.max(least);
        self.collector.goal.set(place, bytes);
        // Each collection that frees nothing leaves half of the room for the next one, so there are only few of them.
        let half = |first: Word, end: Word, room: usize| end + ((room / 8) as u32).saturating_sub(end - first) / 2;
        self.collector.full = EndWords {
            objects: half(FIRST_OBJECT, ends.objects, rooms.0),
            thunks: half(FIRST_THUNK, ends.thunks, rooms.1),
        };
        self.par.team.set_goal(bytes);
        sys::set_due(bytes);
        self.let_helpers_use(bytes);
    }

    /// How many bytes of objects can come before the next look. Thunks and tables have no limit of their own, so this expects as many
    /// of them as there were since the last look. `old` is what lies before the fence.
    pub(super) fn next_step(&mut self, old: usize) -> usize {
        self.heap.look_at_huge_pages();
        let ends = self.heap.end_words();
        let last = std::mem::replace(&mut self.collector.goal.last, ends);
        let objects = ends.objects.saturating_sub(last.objects) as usize * 8;
        let tables = self.bytes_of_tables();
        let last_tables = std::mem::replace(&mut self.collector.goal.last_tables, tables);
        let thunks = ends.thunks.saturating_sub(last.thunks) as usize * 8;
        let others = thunks + tables.saturating_sub(last_tables);
        let settled = self.collector.settled;
        let made = [(ends.objects, settled.objects), (ends.thunks, settled.thunks)];
        let made = made.map(|(end, settled)| end.saturating_sub(settled) as usize * 8);
        if self.options.collect_stress == 0
            && !self.par.team.has_results()
            && let Some(needed) =
                self.heap.needed(self.collector.goal.bytes.max(self.par.team.room_for_results()), made)
        {
            self.alone(|vm| vm.heap.give_back(needed));
        }
        let left = self.collector.goal.bytes.max(Goal::least_after(old)).saturating_sub(bytes_before(ends));
        let step = left.min(sys::step_in_memory(MOST_STEP)).max(LEAST_STEP);
        // After a collection there is nothing to compare, but the program mostly goes on as before.
        if objects >= LEAST_STEP || others >= MOST_STEP {
            self.collector.goal.others = others as f64 / objects.max(1) as f64;
        }
        (step as f64 / (1.0 + self.collector.goal.others)) as usize + LEAST_STEP / 16
    }
}
