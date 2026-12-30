//! Between two results of a loop that turns one value after the other into text.
//!
//! A result leaves values in cells that existed before it, as each host does in `flake.nixosConfigurations`. The next result
//! can read them, so a collection has to keep them, and the heap grows with each result. But nobody needs these values: a cell
//! can compute its value again.
//!
//! So if a collection does not free enough, the loop keeps a copy of the whole heap. When the heap is large again, the copy goes
//! back, and what was made after it is gone. The evaluator is then in a state that it had before, so nobody can see a
//! difference. This needs:
//!
//! - The same code waits below the loop as before, and what the loop holds is older than the copy.
//! - There was no message. The cell that wrote it could write it again.
//! - The other tables of `Vm` forget each word that is newer than the copy.
//! - After an error, the program evaluates everything again. See `Vm::has_forgotten`.
//!
//! With several threads there is no way back, because the helpers have parts of the next results already.

use super::*;
use crate::builtins::messages;
use crate::table::give_back;

/// The heap can grow by so much before the copy goes back, or by a part of the copy, if that is more.
const LEAST_STEP: usize = 256 * MIB;
const PART: usize = 2;
/// If the results cost so many times more bytes than without a way back, they need values that got lost.
const MAX_COST: usize = 2;

/// After so many copies that never went back, for example because of messages, the loop makes no more.
const MAX_MISSES: usize = 2;

/// `Options::collect_stress` makes a new copy after so many results.
const TEST_PERIOD: usize = 16;

/// What such a loop has to keep between its results. At its end, it calls `Vm::end_results`.
#[derive(Default)]
pub struct Results {
    count: usize,
    /// The number of the last copy that this loop made. `Collector::copy` has it as long as it is of use.
    copy: u64,
    misses: usize,
}

pub(super) struct Copy {
    number: u64,
    ends: EndWords,
    objects: Vec<u32>,
    thunks: Vec<u32>,
    /// The code that waits below the loop: how many records, and the end of the operand stack.
    below: (usize, *mut u32),
    messages: usize,
    /// `Results::count` when the evaluator was in this state for the first and for the last time.
    first: usize,
    count: usize,
    /// How many bytes a result needed directly after the copy was made.
    usual_cost: Option<usize>,
}

impl Results {
    /// For a loop whose results are small: it makes no copies.
    pub fn small() -> Results {
        Results { misses: MAX_MISSES, ..Results::default() }
    }
}

impl Copy {
    fn bytes(&self) -> usize {
        bytes_before(self.ends)
    }

    fn step(&self) -> usize {
        LEAST_STEP.max(self.bytes() / PART)
    }

    fn free(self) {
        give_back(self.objects);
        give_back(self.thunks);
    }

    fn has(&self, w: Word) -> bool {
        if is_thunk(w) { w < self.ends.thunks } else { w < self.ends.objects || !is_obj(w) }
    }

    /// The word itself, if it is as old as the copy.
    fn old_word(&self, w: Word) -> Option<Word> {
        self.has(w).then_some(w)
    }
}

impl Vm {
    /// The loop has its next result, and it holds only words from `Vm::keep`. This is a safe point.
    #[inline(always)]
    pub fn between_results(&mut self, caller: Caller, results: &mut Results) {
        results.count += 1;
        if self.heap.is_past_outer_limit() && caller.is_known() {
            self.between_results_now(caller, results);
        }
    }

    pub fn end_results(&mut self, results: &mut Results) {
        if let Some(copy) = self.take_copy(results) {
            copy.free();
        }
    }

    /// The copy of this loop, and not one of a loop around it.
    fn take_copy(&mut self, results: &Results) -> Option<Copy> {
        self.collector.copy.take_if(|copy| copy.number == results.copy)
    }

    /// Before a collection that moves something behind the fence. Then a copy with a part of that is of no use, because the words
    /// of the loop change.
    pub(super) fn drop_copy_after(&mut self, fence: EndWords) {
        let is_moved = |copy: &mut Copy| fence.objects < copy.ends.objects || fence.thunks < copy.ends.thunks;
        if let Some(copy) = self.collector.copy.take_if(is_moved) {
            copy.free();
        }
    }

    #[cold]
    #[inline(never)]
    fn between_results_now(&mut self, caller: Caller, results: &mut Results) {
        if self.collector.is_off {
            return;
        }
        let bytes = bytes_before(self.heap.end_words());
        let copy = self.take_copy(results);
        let goal = copy.as_ref().map_or(self.collector.goal.low(), |copy| copy.bytes() + copy.step());
        let stress = self.options.collect_stress != 0;
        if bytes < goal && !stress {
            if copy.is_some() {
                self.collector.copy = copy;
            }
            return self.look_later();
        }
        if let Some(mut copy) = copy {
            let cost = (bytes - copy.bytes()) / (results.count - copy.count).max(1);
            let is_usual = cost / MAX_COST <= *copy.usual_cost.get_or_insert(cost);
            let is_good = if stress { !results.count.is_multiple_of(TEST_PERIOD) } else { is_usual };
            if is_good && self.can_go_back(&copy) {
                copy.count = results.count;
                unsafe { self.go_back(&copy) };
                self.collector.copy = Some(copy);
                return self.look_later();
            }
            results.misses += (copy.count == copy.first) as usize;
            copy.free();
        }
        let count = self.collector.count;
        self.safe_point_now(caller, [], &mut []);
        let is_useful = stress || self.collector.goal.is_poor && results.misses < MAX_MISSES;
        let is_possible = self.collector.copy.is_none() && !self.heap.is_shared();
        let may_copy = is_possible && self.options.heap_step != usize::MAX;
        if self.collector.count > count && is_useful && may_copy {
            results.copy = self.copy_heap(results.count);
        }
    }

    /// Returns the number of the copy.
    fn copy_heap(&mut self, count: usize) -> u64 {
        let ends = self.heap.end_words();
        // SAFETY: everything before the ends exists.
        let words = |first: Word, end: Word| unsafe {
            std::slice::from_raw_parts(at(first), (end - first) as usize * 2).to_vec()
        };
        self.collector.copies += 1;
        let copy = Copy {
            number: self.collector.copies,
            ends,
            objects: words(FIRST_OBJECT, ends.objects),
            thunks: words(FIRST_THUNK, ends.thunks),
            below: (self.records().len(), self.machine.sp),
            messages: messages::count(),
            first: count,
            count,
            usual_cost: None,
        };
        // A collection inside of a result is only for a very large one.
        self.set_goal(0, copy.bytes() + 2 * copy.step());
        self.collector.copy = Some(copy);
        self.collector.copies
    }

    fn can_go_back(&mut self, copy: &Copy) -> bool {
        let floor = self.collector.floor;
        (self.records().len(), self.machine.sp) == copy.below
            && messages::count() == copy.messages
            && (floor.objects <= copy.ends.objects && floor.thunks <= copy.ends.thunks)
            && self.collector.places.iter().all(|&place| match place {
                Place::Attribute(origin, _) | Place::Set(origin, _) => self.origins.is_all(origin, &|w| copy.has(w)),
                _ => true,
            })
            && self
                .collector
                .handles
                .words()
                .map(|word| *word)
                .chain(self.collector.kept.iter().copied())
                .all(|w| copy.has(w))
    }

    /// The caller has checked `can_go_back`.
    unsafe fn go_back(&mut self, copy: &Copy) {
        let texts = self.forget_derivations(|word| copy.has(word));
        unsafe {
            for (first, words) in [(FIRST_OBJECT, &copy.objects), (FIRST_THUNK, &copy.thunks)] {
                std::ptr::copy_nonoverlapping(words.as_ptr(), at(first), words.len());
            }
            crate::sys::clean(self.machine.sp.addr(), OPERANDS_END);
            let poison = (self.options.collect_stress != 0).then_some(POISON);
            self.heap.shrink(copy.ends, poison);
        }
        if cfg!(debug_assertions) {
            self.heap.note_starts(copy.ends, [Vec::new(), Vec::new()]);
        }
        self.collector.borders.retain(|border| border.objects <= copy.ends.objects);
        self.collector.settled = copy.ends;
        self.collector.crossings.forget();
        self.move_tables(&|word| copy.old_word(word));
        self.files.renew_cells(&mut self.heap, |word| copy.has(word));
        self.keep_output_texts(texts);
        self.collector.returns += 1;
        self.par.has_forgotten = true;
        #[cfg(debug_assertions)]
        check::check_words(self);
    }
}
