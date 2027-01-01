//! A collection while other threads evaluate, too.
//!
//! Only the main thread starts one, at the same safe points as without helpers. The helpers end their tasks at the next thunk
//! that they force, and give back the thunks that they have. After that, they have no words but those in their caches, and only
//! the stacks of the main thread count. The main thread joins all parts of the heap, and the helpers get new ones after the
//! collection.
//!
//! The main thread can wait for a helper that makes much garbage. So a helper gives up when the heap is larger than what the
//! main thread allows, and the main thread goes on with the thunk.

use super::*;
use crate::error::Errors;
use crate::heap::{read_pair, write_pair};
use crate::sys::{HELPER_OPERANDS, Part};

impl Vm {
    /// How many bytes of the heap the threads can have without a use for them.
    pub(crate) fn unused_room(&self) -> usize {
        if !par::is_on() {
            return 0;
        }
        self.par.team.width() as usize * Part::BOTH_STEPS
    }

    /// Calls `work` while no helper runs and this thread has the whole heap. `None` if that is not possible.
    pub(super) fn alone<T>(&mut self, work: impl FnOnce(&mut Vm) -> T) -> Option<T> {
        if !self.heap.is_shared() {
            return Some(work(self));
        }
        let Some(areas) = self.par.team.pause() else {
            self.collector.is_off = true;
            self.heap.stop_looking();
            return None;
        };
        self.take_thunks();
        crate::ahead::start_pause(self.heap.rest());
        self.heap.join(areas);
        self.shorten_logs();
        let needs_locks = par::need_locks(false);
        let result = work(self);
        par::need_locks(needs_locks);
        self.heap.share();
        crate::ahead::end_pause();
        self.par.team.resume();
        Some(result)
    }

    /// Whether the next collection frees what nobody needs of the logs, and whether it has to be one of the whole heap then. With a copy
    /// of the heap, old numbers of spans can come back.
    pub(super) fn sweeps_logs(&self, of_all: bool) -> bool {
        let is_test = self.options.collect_stress != 0 && !of_all;
        par::is_on() && self.collector.copy.is_none() && (is_test || self.early.table().needs_sweep(of_all))
    }

    pub(super) fn sweep_logs(&mut self, live: Vec<u32>) {
        let was_full = self.early.table().is_full();
        self.early.sweep(live);
        if was_full && !self.early.table().is_full() {
            self.par.team.need_help_again();
        }
    }

    /// The helpers may work until the heap has so many bytes, and some more: the main thread needs time to come to a safe point
    /// where a collection is of use.
    pub(super) fn let_helpers_use(&mut self, bytes: usize) {
        let is_resting = self.collector.goal.is_resting(crate::ahead::all_bytes());
        self.collector.is_resting = is_resting;
        let mut most = bytes.saturating_add(bytes / 16);
        crate::sys::note_touched(self.heap.resident());
        if let Some(all) = crate::sys::most_for_helpers() {
            most = most.min(all.saturating_sub(self.other_bytes()));
        }
        self.par.team.set_room(if is_resting { 0 } else { most });
        crate::sys::set_heap_goal(bytes.max(self.par.team.room_for_results()), self.par.team.width().max(1) as usize);
    }

    /// For a helper that wakes: a collection can have moved or freed all that it remembers.
    pub(crate) fn forget_before_pause(&mut self) {
        if self.par.team.is_other_pause(&mut self.collector.last_pause) {
            // Its caches went away with its area.
            self.heap.forget_pieces();
            self.early.forget_before_sweep();
            self.error = Errors::new();
            self.shapes.forget_plans();
            self.slow.forget_plans();
            self.origins.forget_pairs();
            debug_assert!(self.par.failed.is_empty() && self.collector.is_empty(), "a helper has words in a pause");
            // A frame can start with what was on the operand stack before. This thread runs nothing now.
            let start = self.machine.sp.addr();
            unsafe { crate::sys::clean(start, start + HELPER_OPERANDS) };
        }
    }

    /// Gives the thunks that failed their recipes back, or takes these away again. The second pass needs them.
    pub(super) fn swap_failed(&mut self) {
        for failure in &mut self.par.failed {
            unsafe {
                let (state, second) = read_pair(at(failure.thunk));
                write_pair(at(failure.thunk), failure.state, failure.second);
                (failure.state, failure.second) = (state, second);
            }
        }
    }
}
