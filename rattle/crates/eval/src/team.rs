//! What a `Vm` does as one of several threads: claims, results, and what only a sequential evaluation does right. See `par.rs`.
//!
//! An evaluation with several threads is a first pass. If it fails, `Vm::go_alone` prepares a second pass with one thread. It
//! evaluates only what failed, and finds the error of Nix with all of its text. What needs the order of a sequential evaluation
//! calls `Vm::need_order`. Then the program starts again with one thread and a new heap.

use crate::error::{Class, Errors, Failed};
use crate::heap::{at, both, read_shared, state, write_pair};
use crate::par::{self, Settings, Team, Waited};
use crate::run::Record;
use crate::vm::Vm;
use crate::word::*;

/// The native stack of a helper thread. Only touched pages take memory.
pub(crate) const NATIVE_STACK: usize = 256 << 20;
/// A helper with more nested native functions gives up.
pub(crate) const HELPER_NATIVE_DEPTH: u32 = 4000;
/// How often a `tryEval` of a helper can catch an error in one task. A helper gives a thunk that failed back, so the thunk runs
/// again each time.
const MOST_CAUGHT: u32 = 200;
/// A helper makes no longer list from a number alone. Perhaps nobody needs it, and it would take the memory of the others.
const MOST_ITEMS: usize = 1 << 22;
/// See `Vm::count_doubt`.
const MOST_DOUBTS: u32 = 10_000;

/// The fields of `Vm` for this module.
pub struct Par {
    pub(crate) team: Team,
    /// The number of this thread. The main thread has 0.
    pub(crate) me: u32,
    /// This thread gives up what it does. No `tryEval` catches it.
    pub(crate) stopped: bool,
    needs_order: bool,
    is_second: bool,
    caught: u32,
    failed: Vec<Failure>,
    /// How many walks through a set are active whose order is not that of Nix.
    unordered: u32,
    /// Nix perhaps does not evaluate what this thread evaluates now, because it knows the result before.
    pub(crate) is_in_doubt: bool,
    /// How many comparisons were in doubt.
    doubts: u32,
    /// A helper did not evaluate the text of an `addErrorContext`, which can print something.
    pub(crate) has_skipped: bool,
    /// How many cells were given away before there were helpers.
    pub(crate) offered: u32,
}

/// A thunk that failed in the first pass, as it was before.
struct Failure {
    thunk: Word,
    state: u32,
    second: Word,
}

pub(crate) enum Claim {
    Mine,
    /// The thunk has another state now.
    Again,
    /// This thread has to give up.
    Stop,
}

impl Par {
    pub fn new(settings: Settings) -> Par {
        Par::with(Team::new(settings), 0)
    }

    pub fn again(&self, helper: u32) -> Par {
        Par::with(self.team.again(helper), helper)
    }

    fn with(team: Team, me: u32) -> Par {
        Par {
            team,
            me,
            stopped: false,
            needs_order: false,
            is_second: false,
            caught: 0,
            failed: Vec::new(),
            unordered: 0,
            is_in_doubt: false,
            doubts: 0,
            has_skipped: false,
            offered: 0,
        }
    }

    pub(crate) fn start_task(&mut self) {
        (self.stopped, self.is_in_doubt, self.has_skipped) = (false, false, false);
        (self.caught, self.unordered) = (0, 0);
    }
}

impl Vm {
    #[inline(always)]
    pub(crate) fn is_helper(&self) -> bool {
        self.par.me != 0
    }

    /// Whether this thread runs the thunk with this state.
    #[inline(always)]
    pub(crate) fn is_own(&self, state: u32) -> bool {
        par::is_busy(state) && par::owner_of(state) == self.par.me
    }

    // Thunks.

    /// Whether this thread can go on with its evaluation.
    #[inline(always)]
    pub(crate) fn can_start(&mut self) -> bool {
        self.heap.keep_room(self.is_helper()) && !self.par.stopped
    }

    /// Marks a thunk with the state `busy`. `state` and `second` are what it had.
    #[inline(always)]
    pub(crate) unsafe fn claim(
        &mut self,
        thunk: *mut u32,
        state: u32,
        second: Word,
        busy: u32,
        (sp, cs): (*mut u32, *mut Record),
    ) -> Claim {
        let is_full = || cs.addr() > self.machine.control_limit || sp.addr() > self.machine.operand_limit;
        if self.is_helper() && (self.par.stopped || self.par.team.must_stop() || is_full())
            || !self.heap.keep_room(self.is_helper())
        {
            return Claim::Stop;
        }
        let claimed = both(busy | self.par.me << par::OWNER_SHIFT, second);
        if unsafe { par::change_both(thunk, both(state, second), claimed) } { Claim::Mine } else { Claim::Again }
    }

    /// Writes the value of a thunk that this thread has claimed. False if this thread has to give up.
    #[inline(always)]
    pub(crate) unsafe fn finish_thunk(&mut self, cell: Word, done: u32, value: Word) -> bool {
        if self.is_helper() {
            return unsafe { self.finish_as_helper(cell, done, value) };
        }
        let before = unsafe { par::swap_both(at(cell), both(done, value)) } as u32;
        if par::is_busy(before) && before & par::WAITED != 0 {
            self.wake_waiters(cell);
        }
        true
    }

    /// The main thread can have taken the thunk.
    #[inline(always)]
    unsafe fn finish_as_helper(&mut self, cell: Word, done: u32, value: Word) -> bool {
        loop {
            let (state, second) = unsafe { read_shared::<true>(at(cell)) };
            if self.par.stopped || !self.is_own(state) {
                self.stop();
                self.release_own(cell);
                return false;
            }
            if unsafe { par::change_both(at(cell), both(state, second), both(done, value)) } {
                if state & par::WAITED != 0 {
                    self.wake_waiters(cell);
                }
                return true;
            }
        }
    }

    /// Makes a thunk of this thread as it was before the claim.
    #[cold]
    #[inline(never)]
    pub(crate) fn release_own(&mut self, cell: Word) {
        self.release(cell, self.par.me);
    }

    /// Takes a thunk from its owner, if that is still `owner`.
    fn release(&mut self, cell: Word, owner: u32) {
        loop {
            // SAFETY: a thunk that somebody claimed.
            let (state, second) = unsafe { read_shared::<true>(at(cell)) };
            if !par::is_busy(state) || par::owner_of(state) != owner {
                return;
            }
            if unsafe { par::change_both(at(cell), both(state, second), both(par::unclaimed(state), second)) } {
                if state & par::WAITED != 0 {
                    self.wake_waiters(cell);
                }
                return;
            }
        }
    }

    /// Notes a thunk that has the state `FAILED` now, for the second pass.
    pub(crate) fn note_failure(&mut self, thunk: Word, before: u64) {
        let (state, second) = (before as u32, (before >> 32) as Word);
        if par::is_busy(state) {
            self.par.failed.push(Failure { thunk, state: par::unclaimed(state), second });
            if state & par::WAITED != 0 {
                self.wake_waiters(thunk);
            }
        } else if state != state::FAILED {
            // An application ran a second time inside of itself and has written its value over the function.
            self.par.needs_order = true;
        }
    }

    /// For a thunk that is busy or has failed. False if this thread cannot get its value: it is a failure.
    #[cold]
    #[inline(never)]
    pub(crate) fn meet_busy(&mut self, cell: Word, state: u32) -> bool {
        debug_assert!(par::holds_no_lock(self.par.me));
        if state == state::FAILED || self.is_own(state) {
            if self.is_helper() {
                self.stop();
            }
            return false;
        }
        if self.is_helper() && self.par.team.must_stop() {
            self.stop();
            return false;
        }
        let mut area = self.heap.take_area();
        let waited = self.par.team.wait(cell, &mut area);
        self.heap.set_area(area);
        match waited {
            Waited::Changed => true,
            Waited::Cycle if self.is_helper() => {
                self.stop();
                false
            }
            // The helper that has this thunk waits for the main thread, so that runs it again.
            Waited::Cycle => {
                self.release(cell, par::owner_of(state));
                true
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn wake_waiters(&mut self, cell: Word) {
        let mut area = self.heap.take_area();
        self.par.team.wake_waiters(cell, &mut area);
        self.heap.set_area(area);
    }

    // The order of a sequential evaluation.

    /// Makes the current error one that nobody catches.
    #[cold]
    #[inline(never)]
    pub(crate) fn stop(&mut self) -> Word {
        self.par.stopped = true;
        self.fail(Class::Stopped, "")
    }

    /// `Err` if this thread is stopped. For code after a call that has no result.
    pub(crate) fn go_on(&self) -> Result<(), Failed> {
        if self.par.stopped { Err(Failed) } else { Ok(()) }
    }

    /// Counts an error that `tryEval` is about to catch.
    pub(crate) fn may_catch(&mut self) -> bool {
        self.par.caught += self.is_helper() as u32;
        if self.par.caught > MOST_CAUGHT || self.par.has_skipped {
            self.stop();
        }
        !self.par.stopped
    }

    /// Whether everything ran in the order of Nix until now.
    #[inline(always)]
    pub(crate) fn knows_order(&self) -> bool {
        !par::is_on() && !self.par.is_second
    }

    /// Whether the program has to start again with one thread.
    pub fn needs_order(&self) -> bool {
        self.par.needs_order
    }

    /// For something that only a sequential evaluation does right. `Err` ends this evaluation.
    #[cold]
    pub fn need_order(&mut self) -> Result<(), Failed> {
        if self.knows_order() {
            return Ok(());
        }
        self.note_order();
        self.stop();
        Err(Failed)
    }

    /// As `need_order`, at the end of the evaluation.
    pub(crate) fn note_order(&mut self) {
        self.par.needs_order = true;
    }

    /// Whether a cell has a value that is perhaps from the first pass, so Nix perhaps does not have it yet. Nobody reads the
    /// texts of the first pass itself.
    pub(crate) fn is_early(&self, cell: Word) -> bool {
        self.par.is_second && is_thunk(cell) && self.heap.done(cell).is_some()
    }

    /// Calls a function that goes through so many cells of a set in any order. Its result does not depend on the order, but its
    /// error does.
    #[inline(always)]
    pub(crate) fn unordered<T>(
        &mut self,
        count: usize,
        walk: impl FnOnce(&mut Vm) -> Result<T, Failed>,
    ) -> Result<T, Failed> {
        if count < 2 || self.knows_order() {
            return walk(self);
        }
        self.par.unordered += 1;
        let result = walk(self);
        self.par.unordered -= 1;
        if result.is_err() {
            self.need_order()?;
        }
        result
    }

    /// A comparison of values that contain themselves has no end if nobody knows that Nix ends it.
    pub(crate) fn count_doubt(&mut self) -> Result<(), Failed> {
        self.par.doubts += self.par.is_in_doubt as u32;
        if self.par.doubts > MOST_DOUBTS { self.need_order() } else { Ok(()) }
    }

    /// For something that only the main thread does, because it reads other places or gives warnings from places that have no `Vm`.
    #[inline]
    pub(crate) fn need_main(&mut self) -> Result<(), Failed> {
        if self.is_helper() {
            self.stop();
            return Err(Failed);
        }
        if self.par.unordered > 0 { self.need_order() } else { Ok(()) }
    }

    /// Whether this thread can make a new list of `n` items. If not, it is stopped.
    pub(crate) fn may_make_items(&mut self, n: usize) -> bool {
        if self.is_helper() && n > MOST_ITEMS {
            self.stop();
            return false;
        }
        true
    }

    /// Whether the evaluation can write a text to stderr now. All texts come through here. If this thread is stopped after a
    /// `false`, the text comes later: from the main thread, or after a new start.
    pub(crate) fn may_print(&mut self) -> bool {
        if self.is_helper() {
            self.stop();
            return false;
        }
        // The first pass has written all texts up to the error.
        if self.par.is_second || self.par.stopped || !self.can_speak() {
            return false;
        }
        self.par.unordered == 0 || self.need_order().is_ok()
    }

    /// Prepares the second pass, after an error of the first one. The caller evaluates the same cells again. If this gives
    /// false, or `needs_order` does later, the program has to start again with one thread.
    ///
    /// The thunks that failed get their recipes back. Nearly all other thunks have their values.
    pub fn go_alone(&mut self) -> bool {
        par::wait_idle(self);
        // The thunks of a helper that has left are still busy.
        self.par.needs_order |= self.par.team.has_lost();
        self.par.team.end();
        if self.par.needs_order {
            return false;
        }
        for Failure { thunk, state, second } in std::mem::take(&mut self.par.failed).into_iter().rev() {
            // SAFETY: the address of a thunk, and there is one thread now.
            unsafe { write_pair(at(thunk), state, second) };
        }
        self.heap.take_all();
        self.error = Errors::new();
        self.par.stopped = false;
        self.par.is_second = true;
        true
    }
}
