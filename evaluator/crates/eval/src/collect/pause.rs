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
        let needs_locks = par::need_locks(false);
        let result = work(self);
        par::need_locks(needs_locks);
        self.heap.share();
        crate::ahead::end_pause();
        self.par.team.resume();
        Some(result)
    }

    /// The helpers may work until the heap has so many bytes, and some more: the main thread needs time to come to a safe point
    /// where a collection is of use.
    pub(super) fn let_helpers_use(&mut self, bytes: usize) {
        let is_resting = self.collector.goal.rest > 0;
        let most = bytes.saturating_add(bytes / 16);
        self.par.team.set_room(if is_resting { 0 } else { most }, 0);
        crate::sys::set_heap_goal(bytes, self.par.team.width().max(1) as usize);
    }

    /// The limit during `Vm::settle`, where nobody can make a pause. The cells that the main thread waits for get much more: with
    /// no room, they have no answer, and then the whole program starts again with one thread.
    pub(crate) fn let_helpers_use_for_asked(&mut self) {
        let taken = Part::Objects.taken() + Part::Thunks.taken();
        let goal = self.collector.goal.bytes;
        let most = goal + goal / 16;
        let for_asked = most.max(taken + (taken / 2).clamp(FIRST_GOAL / 2, 2 * FIRST_GOAL));
        match self.collector.is_off {
            true => self.par.team.set_room(usize::MAX, usize::MAX),
            false => self.par.team.set_room(most, for_asked),
        }
    }

    /// The same limit as before `Vm::settle`.
    pub(crate) fn let_helpers_use_again(&mut self) {
        if !self.collector.is_off {
            self.let_helpers_use(self.collector.goal.bytes);
        }
    }

    /// For a helper that wakes: a collection can have moved or freed all that it remembers.
    pub(crate) fn forget_before_pause(&mut self) {
        if self.par.team.is_other_pause(&mut self.collector.last_pause) {
            // Its caches went away with its area.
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
