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
    copy: Option<Copy>,
    misses: usize,
}

struct Copy {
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

impl Copy {
    fn bytes(&self) -> usize {
        bytes_before(self.ends)
    }

    fn step(&self) -> usize {
        LEAST_STEP.max(self.bytes() / PART)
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
    /// The loop has its next result, and it holds only the sets and lists in `open`. This is a safe point.
    #[inline(always)]
    pub fn between_results(&mut self, caller: Caller, results: &mut Results, open: &mut Vec<Word>) {
        results.count += 1;
        if self.heap.is_past_outer_limit() && caller.is_known() {
            self.between_results_now(caller, results, open);
        }
    }

    pub fn end_results(&mut self, results: &mut Results) {
        if let Some(copy) = results.copy.take() {
            give_back(copy.objects);
            give_back(copy.thunks);
            self.collector.has_copy = false;
        }
    }

    #[cold]
    #[inline(never)]
    fn between_results_now(&mut self, caller: Caller, results: &mut Results, open: &mut Vec<Word>) {
        if self.collector.is_off {
            return;
        }
        let bytes = bytes_before(self.heap.end_words());
        let goal = match &results.copy {
            Some(copy) => copy.bytes() + copy.step(),
            None => self.collector.goal.bytes,
        };
        if bytes < goal && self.options.collect_stress == 0 {
            return self.look_later();
        }
        let stress = self.options.collect_stress != 0;
        if let Some(copy) = &mut results.copy {
            let cost = (bytes - copy.bytes()) / (results.count - copy.count).max(1);
            let is_usual = cost / MAX_COST <= *copy.usual_cost.get_or_insert(cost);
            let is_good = if stress { !results.count.is_multiple_of(TEST_PERIOD) } else { is_usual };
            if is_good && self.can_go_back(copy, open) {
                copy.count = results.count;
                unsafe { self.go_back(copy) };
                return self.look_later();
            }
            results.misses += (copy.count == copy.first) as usize;
            self.end_results(results);
        }
        let count = self.collector.count;
        self.safe_point_now(caller, [], &mut [open]);
        let is_useful = stress || self.collector.goal.is_poor && results.misses < MAX_MISSES;
        let is_possible = !self.collector.has_copy && !self.heap.is_shared();
        let may_copy = is_possible && self.options.heap_step != usize::MAX;
        if self.collector.count > count && is_useful && may_copy {
            results.copy = Some(self.copy_heap(results.count));
        }
    }

    fn copy_heap(&mut self, count: usize) -> Copy {
        let ends = self.heap.end_words();
        // SAFETY: everything before the ends exists.
        let words = |first: Word, end: Word| unsafe {
            std::slice::from_raw_parts(at(first), (end - first) as usize * 2).to_vec()
        };
        let copy = Copy {
            ends,
            objects: words(FIRST_OBJECT, ends.objects),
            thunks: words(FIRST_THUNK, ends.thunks),
            below: (self.records().len(), self.machine.sp),
            messages: messages::count(),
            first: count,
            count,
            usual_cost: None,
        };
        self.collector.has_copy = true;
        // A collection inside of a result is only for a very large one.
        self.set_goal(copy.bytes() + 2 * copy.step());
        copy
    }

    fn can_go_back(&mut self, copy: &Copy, open: &[Word]) -> bool {
        let floor = self.collector.floor;
        (self.records().len(), self.machine.sp) == copy.below
            && messages::count() == copy.messages
            && (floor.objects <= copy.ends.objects && floor.thunks <= copy.ends.thunks)
            && open.iter().chain(self.collector.handles.words().map(|word| &*word)).all(|&word| copy.has(word))
    }

    /// The caller has checked `can_go_back`.
    unsafe fn go_back(&mut self, copy: &Copy) {
        let texts = self.forget_derivations(|word| copy.has(word));
        let old_word = |word| copy.old_word(word);
        unsafe {
            for (first, words) in [(FIRST_OBJECT, &copy.objects), (FIRST_THUNK, &copy.thunks)] {
                std::ptr::copy_nonoverlapping(words.as_ptr(), at(first), words.len());
            }
            crate::sys::clean(self.machine.sp.addr(), OPERANDS_END);
            let poison = (self.options.collect_stress != 0).then_some(POISON);
            self.heap.shrink(copy.ends, poison, old_word, &|from, to| crate::sys::zero(from, to));
        }
        if cfg!(debug_assertions) {
            self.heap.note_starts(copy.ends, [Vec::new(), Vec::new()]);
        }
        self.collector.borders.retain(|border| border.objects <= copy.ends.objects);
        self.collector.settled = copy.ends;
        self.collector.crossings.forget();
        self.origins.move_lists(old_word);
        self.aliases.move_words(old_word);
        self.error.cycle = old_word(self.error.cycle).unwrap_or(NONE);
        self.par.team.move_words(old_word);
        self.par.failed.retain(|failure| copy.has(failure.thunk));
        self.sets.forget_searches();
        self.shapes.forget_lists();
        self.files.renew_cells(&mut self.heap, |word| copy.has(word));
        self.keep_output_texts(texts);
        self.collector.returns += 1;
        self.par.has_forgotten = true;
        #[cfg(debug_assertions)]
        check::check_words(self);
    }
}
