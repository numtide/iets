//! What a `Vm` does as one of several threads: claims, results, and what only a sequential evaluation does right. See `par.rs`.
//!
//! An evaluation with several threads is a first pass. If it fails, `Vm::go_alone` prepares a second pass with one thread. It
//! evaluates only what failed, and finds the error of Nix with all of its text. What needs the order of a sequential evaluation
//! calls `Vm::need_order`. Then the program starts again with one thread and a new heap.

use std::mem::swap;
use std::panic::Location;
use std::time::Instant;

use crate::ahead::pace;
use crate::by_word::ByWord;
use crate::drv::Drafts;

use native::near::Processors;

use crate::error::{Class, Failed};
use crate::r#gen::Parser;
use crate::heap::{Area, at, both, read_pair, read_shared, state, write_pair};
use crate::par::{self, Settings, Team, Waited};
use crate::run::Record;
use crate::set::SetState;
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

/// How often a `tryEval` of a helper can catch an error in one task. A helper gives a thunk that failed back, so the thunk runs
/// again each time.
const MOST_CAUGHT: u32 = 200;

/// The fields of `Vm` for this module.
pub struct Par {
    pub team: Team,
    /// The number of this thread. The main thread has 0.
    pub(crate) me: u32,
    /// This thread gives up what it does. No `tryEval` catches it.
    pub(crate) stopped: bool,
    /// The first place that asked for a new start with one thread.
    order: Option<&'static Location<'static>>,
    is_second: bool,
    /// See `Vm::note_mixed`.
    has_mixed: bool,
    /// The first pass did not come to the texts of what runs now, or not to all those before them.
    pub(crate) has_new_texts: bool,
    /// The text of an `addErrorContext` runs whose error a `tryEval` catches. So an error in it has no second pass.
    pub(crate) is_caught_context: bool,
    caught: u32,
    pub(crate) failed: Vec<Failure>,
    /// In a second pass: the thunks of `failed` whose errors a `tryEval` caught, with the numbers of these errors.
    pub(crate) caught_before: Vec<(Word, u32)>,
    /// How many walks through a set are active whose order is not that of Nix.
    unordered: u32,
    /// A helper did not evaluate the text of an `addErrorContext`, which can print something.
    pub(crate) has_skipped: bool,
    /// A copy of the process has evaluated a part of the result. So a cell can have no value here, and one in Nix.
    pub(crate) has_forgotten: bool,
    /// How many cells were given away before there were helpers.
    pub(crate) offered: u32,
    /// The start of the evaluation. It moves on when the host works.
    pub(crate) started: Instant,
    /// How many tasks were too small for another thread.
    pub small: u32,
    /// This helper evaluates a result of a task that has only small ones, as far as somebody knows.
    pub has_small_result: bool,
    /// How often `Vm::settle` had to ask the helpers.
    pub asked: u32,
    /// Where the helpers run that this thread starts, if that is not where it runs itself. Threads with one L3 cache need up to
    /// a third less time than threads with two. The main thread can go everywhere, because it is a thread of the caller, but
    /// the system keeps it near those that wake it.
    pub(crate) near: Option<Processors>,
}

/// A thunk that failed in the first pass, as it was before.
pub(crate) struct Failure {
    pub thunk: Word,
    pub state: u32,
    pub second: Word,
}

/// Tables and buffers that only make a running thread faster. They go to the next thread with the turn, so there is one of each for
/// a turn and not for a thread. A thread without a turn has empty ones.
#[derive(Default)]
pub(crate) struct Caches {
    by_word: ByWord,
    names: sym::Recent,
    sets: SetState,
    parser: Parser,
    drafts: Drafts,
    /// `OpsState::buffer`.
    buffer: Vec<u8>,
}

impl Caches {
    fn new() -> Caches {
        Caches { by_word: ByWord::new(), names: sym::nothing_recent(), parser: Parser::new(), ..Caches::default() }
    }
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

    /// For the evaluation that has the second pass inside.
    pub(crate) fn go_on_after(&mut self, second: &mut Par) {
        // The outer second pass needs the recipes of these, too.
        self.failed = std::mem::take(&mut second.failed);
        self.order = second.order;
        self.has_mixed = second.has_mixed;
        self.has_new_texts = second.has_new_texts;
        self.is_caught_context = second.is_caught_context;
        self.unordered = second.unordered;
    }

    pub fn again(&self, helper: u32) -> Par {
        Par::with(self.team.again(helper), helper)
    }

    fn with(team: Team, me: u32) -> Par {
        Par {
            team,
            me,
            stopped: false,
            order: None,
            is_second: false,
            has_mixed: false,
            has_new_texts: false,
            is_caught_context: false,
            caught: 0,
            failed: Vec::new(),
            caught_before: Vec::new(),
            unordered: 0,
            has_skipped: false,
            has_forgotten: false,
            offered: 0,
            started: Instant::now(),
            small: 0,
            has_small_result: false,
            asked: 0,
            near: None,
        }
    }

    pub(crate) fn start_task(&mut self) {
        (self.stopped, self.has_skipped) = (false, false);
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

    /// Whether this thread evaluates this thunk now.
    pub(crate) fn runs(&self, thunk: Word) -> bool {
        self.is_own(unsafe { par::read(at(thunk)) })
    }

    // Thunks.

    /// Whether this thread can go on with its evaluation.
    #[inline(always)]
    pub(crate) fn can_start<const HELPER: bool>(&mut self) -> bool {
        if self.heap.has_new_part() {
            self.pull();
        }
        let has_to_stop = self.par.stopped || HELPER && self.par.team.must_stop();
        self.keep_room::<HELPER>() && !has_to_stop
    }

    /// Takes new parts of the heap if those of this thread are nearly full. This is the only place that looks at the limits of the
    /// heap between two steps of an evaluation. False: this helper has to give up.
    #[inline(always)]
    fn keep_room<const HELPER: bool>(&mut self) -> bool {
        if !self.heap.needs_parts() {
            return true;
        }
        if HELPER { self.take_parts_ahead() } else { self.heap.take_parts(false) }
    }

    /// Marks a thunk with the state `busy`. `state` and `second` are what it had.
    #[inline(always)]
    pub(crate) unsafe fn claim<const HELPER: bool>(
        &mut self,
        thunk: *mut u32,
        state: u32,
        second: Word,
        busy: u32,
        (sp, cs): (*mut u32, *mut Record),
    ) -> Claim {
        if HELPER && (self.par.stopped || self.par.team.must_stop()) || !self.keep_room::<HELPER>() {
            return Claim::Stop;
        }
        if HELPER && (cs.addr() > self.machine.control_limit || sp.addr() > self.machine.operand_limit) {
            self.par.team.note_too_deep();
            return Claim::Stop;
        }
        let owner = if HELPER { self.par.me } else { 0 };
        let claimed = both(busy | owner << par::OWNER_SHIFT, second);
        if unsafe { par::change_both(thunk, both(state, second), claimed) } { Claim::Mine } else { Claim::Again }
    }

    /// Writes the value of a thunk that this thread has claimed. False if this thread has to give up.
    #[inline(always)]
    pub(crate) unsafe fn finish_thunk<const HELPER: bool>(
        &mut self,
        record: *mut Record,
        done: u32,
        value: Word,
    ) -> bool {
        let cell = unsafe { (*record).kind };
        if HELPER {
            let height = unsafe { self.close_height(record) };
            let done = done | state::EARLY | height;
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
            // After a sign to stop, a long operation leaves its result empty.
            if self.par.stopped || self.par.team.must_stop() || !self.is_own(state) {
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

    /// The thunks of helpers that are in a function of the host for ever become as they were. No other helper runs now.
    pub(crate) fn take_thunks(&mut self) {
        for (owner, vm) in self.par.team.take_gone() {
            // SAFETY: its thread never uses it again.
            let vm = unsafe { &mut *vm };
            for place in 0..vm.records().len() {
                let kind = vm.kind_at(place);
                if is_thunk(kind) {
                    self.release(kind, owner);
                }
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
        } else if state != state::FAILED && !self.knows_order() {
            // An application ran a second time inside of itself and has written its value over the function.
            self.note_order();
        }
    }

    /// For a thunk that is busy or has failed. False if this thread cannot get its value: it is a failure.
    #[cold]
    #[inline(never)]
    pub(crate) fn meet_busy(&mut self, cell: Word, state: u32) -> bool {
        debug_assert!(par::holds_no_lock());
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
        let mut area = self.take_area();
        pace::note_rest(true);
        let waited = self.par.team.wait(cell, &mut area);
        pace::note_rest(false);
        self.set_area(area);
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
        let mut area = self.take_area();
        self.par.team.wake_waiters(cell, &mut area);
        self.set_area(area);
    }

    /// Gives away what belongs to the turn.
    pub(crate) fn take_area(&mut self) -> Area {
        let mut area = self.heap.take_area();
        self.swap_caches(&mut area.caches);
        area
    }

    pub(crate) fn set_area(&mut self, mut area: Area) {
        if area.caches.by_word.texts.is_empty() {
            area.caches = Caches::new();
        }
        self.swap_caches(&mut area.caches);
        self.heap.set_area(area);
    }

    fn swap_caches(&mut self, caches: &mut Caches) {
        swap(&mut self.heap.by_word, &mut caches.by_word);
        swap(&mut self.syms.recent, &mut caches.names);
        swap(&mut self.sets, &mut caches.sets);
        swap(&mut self.parser, &mut caches.parser);
        swap(&mut self.drafts, &mut caches.drafts);
        // These are no caches.
        swap(&mut self.drafts.warnings, &mut caches.drafts.warnings);
        swap(&mut self.drafts.held, &mut caches.drafts.held);
        swap(&mut self.ops.buffer, &mut caches.buffer);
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
        !par::had_helpers()
    }

    /// Whether this evaluation looks for the error of the pass before it.
    pub(crate) fn is_second_pass(&self) -> bool {
        self.par.is_second
    }

    /// Whether the program has to start again with one thread.
    pub fn needs_order(&self) -> bool {
        self.par.order.is_some()
    }

    /// Why, for a log: the line of the evaluator that asked first.
    pub fn reason_for_order(&self) -> String {
        let name = |path: &'static str| path.rsplit_once("src/").map_or(path, |(_, name)| name);
        self.par.order.map_or_else(String::new, |at| format!("{}:{}", name(at.file()), at.line()))
    }

    /// For something that only a sequential evaluation does right. `Err` ends this evaluation.
    #[cold]
    #[track_caller]
    pub fn need_order(&mut self) -> Result<(), Failed> {
        if self.knows_order() && !self.needs_order() {
            return Ok(());
        }
        self.note_order();
        self.stop();
        Err(Failed)
    }

    /// As `need_order`, at the end of the evaluation.
    #[track_caller]
    pub(crate) fn note_order(&mut self) {
        self.par.order.get_or_insert(Location::caller());
    }

    /// There are too many calls. A cell that a helper has evaluated makes no calls in the second pass, so the place can be
    /// another one.
    #[track_caller]
    pub(crate) fn note_deep_error(&mut self) {
        if !self.knows_order() {
            self.note_order();
        }
    }

    /// Whether an error can have other traces than in Nix, because a copy of the process has seen what came before.
    pub fn has_forgotten(&self) -> bool {
        self.par.has_forgotten
    }

    /// Whether the second pass will make the details of an error, because the order of the first one is not that of Nix.
    pub fn has_second_pass(&self) -> bool {
        par::is_on() && !self.knows_order()
    }

    /// Whether a cell has a value that Nix perhaps does not have now. This is for the end of an evaluation, or its error.
    pub(crate) fn is_early(&self, cell: Word) -> bool {
        self.heap.is_early(cell) || self.par.has_mixed && self.has_run(cell)
    }

    /// As `is_early`, for the start of an evaluation that can fail. In the second pass, the first one has done a part of it.
    pub(crate) fn is_early_at_start(&self, cell: Word) -> bool {
        self.is_early(cell) || self.par.is_second && self.has_run(cell)
    }

    fn has_run(&self, cell: Word) -> bool {
        is_thunk(cell) && self.heap.done(cell).is_some()
    }

    /// The main thread has evaluated something that Nix perhaps does not evaluate, or not yet.
    pub(crate) fn note_mixed(&mut self) {
        self.par.has_mixed |= !self.is_helper();
    }

    /// Before a text that shows which cells have a value, at the end of an evaluation. After this, no cell gets a value.
    pub fn prepare_to_show(&mut self) {
        par::wait_idle(self);
        // The thunks of a helper that has left are still busy.
        if self.par.team.has_left() {
            self.note_order();
        }
    }

    /// Calls a function that goes through so many cells of a set in any order. Its result does not depend on the order, but its
    /// error does. The main thread may only do this with cells that are done: see `settle`.
    #[inline(always)]
    #[track_caller]
    pub(crate) fn unordered<T>(
        &mut self,
        count: usize,
        walk: impl FnOnce(&mut Vm) -> Result<T, Failed>,
    ) -> Result<T, Failed> {
        if count < 2 || self.knows_order() {
            return walk(self);
        }
        if self.is_helper() {
            return self.guess(walk);
        }
        self.par.unordered += 1;
        let result = walk(self);
        self.par.unordered -= 1;
        if result.is_err() {
            self.need_order()?;
        }
        result
    }

    /// Whether other threads can help. Until `end_ahead`, this thread evaluates what Nix evaluates later, or not at all if the
    /// others find an error.
    pub(crate) fn start_ahead(&mut self) -> bool {
        // Before the first helper, a text would not ask for a new start.
        if par::is_on() && !par::has_helpers() {
            self.start_helpers();
        }
        self.par.unordered += par::has_helpers() as u32;
        par::has_helpers()
    }

    pub(crate) fn end_ahead(&mut self) {
        self.par.unordered -= 1;
    }

    /// For a part of the evaluation that the host does. A walk in another order than that of Nix can have it, because Nix walks to
    /// its end, too. If it fails, `unordered` asks for the order.
    pub(crate) fn need_main_for_host(&mut self) -> Result<(), Failed> {
        if self.is_helper() {
            self.stop();
            return Err(Failed);
        }
        Ok(())
    }

    /// For something that only the main thread does, because it reads other places or gives warnings from places that have no `Vm`.
    #[inline]
    #[track_caller]
    pub(crate) fn need_main(&mut self) -> Result<(), Failed> {
        if self.is_helper() {
            self.stop();
            return Err(Failed);
        }
        if self.par.unordered > 0 { self.need_order() } else { Ok(()) }
    }

    /// Whether the evaluation can write a text to stderr now. All texts come through here. If this thread is stopped after a
    /// `false`, the text comes later: from the main thread, or after a new start.
    #[track_caller]
    pub(crate) fn may_print(&mut self) -> bool {
        let may_print = self.may_print_later();
        if may_print {
            self.say_held();
        }
        may_print
    }

    /// The same for a text that waits.
    #[track_caller]
    pub(crate) fn may_print_later(&mut self) -> bool {
        if self.par.is_second {
            // The first pass has written all texts up to the error.
            if self.par.has_new_texts {
                self.note_order();
            }
            return false;
        }
        if self.is_helper() {
            self.stop();
            return false;
        }
        if self.par.stopped || !self.can_speak() {
            return false;
        }
        self.par.unordered == 0 && !self.par.has_new_texts || self.need_order().is_ok()
    }

    /// Runs something, perhaps for the first time in the last pass. If it writes a new text, the program starts again with one thread.
    pub(crate) fn with_new_texts<T>(&mut self, are_new: bool, run: impl FnOnce(&mut Vm) -> T) -> T {
        let before = self.par.has_new_texts;
        self.par.has_new_texts |= are_new;
        let result = run(self);
        self.par.has_new_texts = before;
        result
    }

    /// Prepares the second pass, after an error of the first one. The caller evaluates the same cells again. If this gives
    /// false, or `needs_order` does later, the program has to start again with one thread.
    ///
    /// The thunks that failed get their recipes back. Nearly all other thunks have their values.
    pub fn go_alone(&mut self) -> bool {
        self.prepare_to_show();
        self.par.team.end();
        if self.needs_order() {
            return false;
        }
        for Failure { thunk, state, second } in std::mem::take(&mut self.par.failed).into_iter().rev() {
            // SAFETY: the address of a thunk, and there is one thread now.
            let (now, number) = unsafe { read_pair(at(thunk)) };
            if now == state::FAILED && self.par.team.was_caught(thunk) {
                self.par.caught_before.push((thunk, number));
            }
            unsafe { write_pair(at(thunk), state, second) };
        }
        // `run` for one thread does not look at the end of a part.
        let areas = self.par.team.areas();
        self.heap.join(areas);
        self.heap.clean_rest();
        self.error.forget();
        self.par.stopped = false;
        self.par.is_second = true;
        self.look_later();
        true
    }

    /// After a second pass, for the next question. What `tryEval` caught in the first pass has failed for Nix, and its texts are out. So
    /// it must not run again, if the second pass did not need it. Its error is not that of Nix: see `look_for_first_failure`.
    pub(crate) fn fail_caught_again(&mut self, second: &mut Par) {
        for (thunk, number) in std::mem::take(&mut second.caught_before) {
            // SAFETY: as in `go_alone`.
            unsafe {
                let (state, word) = read_pair(at(thunk));
                if matches!(state & 3, state::CODE | state::APPLY) {
                    write_pair(at(thunk), state::FAILED, number);
                    self.par.failed.push(Failure { thunk, state, second: word });
                }
            }
        }
        self.par.team.take_caught(&mut second.team);
    }

    /// At the end of a question. Without helpers, the errors until now are those of Nix, so no second pass has to find them.
    pub(crate) fn keep_failures(&mut self) {
        if self.knows_order() {
            self.par.failed.clear();
            self.par.team.forget_caught();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::par::{How, Task};
    use crate::sys::Part;
    use crate::testing::{eval, eval_and_count, eval_as, eval_as_program, eval_deep, eval_with_threads, many, vm_with};
    use crate::vm::Options;

    /// `work i` takes long enough for a helper to start.
    const WORK: &str = "work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000);";

    #[test]
    fn threads_give_the_values_of_one_thread() {
        for body in [
            "map work (builtins.genList (i: i) 200)",
            "builtins.mapAttrs (n: work) { a = 1; b = 2; c = 3; }",
            "let xs = builtins.genList (i: if i == 0 then work 0 else builtins.elemAt xs (i - 1) + work i) 100; in xs",
            "builtins.concatStringsSep \"-\" (map (i: toString (work i)) (builtins.genList (i: i) 50))",
            "builtins.sort (a: b: a > b) (map work [ 3 1 2 ])",
            "builtins.toJSON (map (i: { x = work i; y = [ (work i) ]; }) [ 1 2 3 ])",
            "map (i: (builtins.tryEval (if i == 3 then throw \"x\" else work i)).success) [ 1 2 3 4 5 ]",
            "rec { a = { x = work 1; }; b = a // { y = work 2; }; c = builtins.attrValues b; d = b == a; e = b == b; }",
            "builtins.groupBy (i: if work i > 1999010 then \"a\" else \"b\") [ 1 20 3 40 ]",
            "(derivation { name = \"x\"; system = \"s\"; builder = \"/b\"; a = work 1; b = [ (work 2) (work 3) ]; }).drvPath",
        ] {
            let expression = format!("let {WORK} in {body}");
            let expected = eval(&expression);
            assert!(!expected.starts_with("error"), "{expected}");
            for count in [2, 8] {
                assert_eq!(eval_with_threads(count, &expression), expected, "{body} with {count} threads");
            }
        }
    }

    #[test]
    fn a_second_pass_finds_the_error_of_nix() {
        for body in [
            "[ (work 1) (throw \"first\") (throw \"second\") (work 2) ]",
            "map (i: if i == 40 || i == 60 then throw \"at ${toString i}\" else work i) (builtins.genList (i: i) 100)",
            "let a = b + work 1; b = a + work 2; in [ (work 3) a b ]",
            "let x = throw \"shared\"; in [ (builtins.tryEval x) (work 1) x ]",
            "builtins.deepSeq { a = throw \"a\"; b = work 1; c = throw \"c\"; } 1",
        ] {
            let expression = format!("let {WORK} in {body}");
            let expected = eval(&expression);
            assert!(expected.starts_with("error"), "{expected}");
            assert_eq!(eval_with_threads(8, &expression), expected, "{body}");
        }
    }

    #[test]
    fn what_nobody_needs_does_not_end_the_program() {
        let expression = format!(
            "let {WORK} text = builtins.foldl' (a: b: a + a) \"${{toString (work 1)}}\" (builtins.genList (x: x) 40);
            items = builtins.genList (x: x) 4000000000;
            in [ (builtins.tryEval (builtins.deepSeq [ (work 1) (throw \"x\") text items (work 2) ] 1)) (work 3) ]"
        );
        assert_eq!(eval_with_threads(8, &expression), "[ { success = false; value = false; } 1999003 ]");
    }

    /// `«repeated»` depends on the order in which Nix makes the names.
    #[test]
    fn a_shared_cell_needs_the_order() {
        let shared = "let b = a; a = { x = 1; }; in builtins.elem a [ b ]";
        assert_eq!(eval_with_threads(4, shared), "true");
        let function = "let b = a; a = x: x; in [ (builtins.elem a [ b ]) ]";
        assert_eq!(eval_with_threads(4, function), eval(function));
        // The main thread knows the order until there are helpers. For Nix, `a` and `b` are two cells.
        for body in ["builtins.elem a [ b ]", "[ a ] == [ b ]", "{ x = a; } == { x = b; }"] {
            let function =
                format!("let {WORK} a = b; b = x: x; in builtins.deepSeq (builtins.genList work 50) ({body})");
            assert_eq!((eval_with_threads(4, &function), eval(&function)), ("false".into(), "false".into()), "{body}");
        }
    }

    #[test]
    fn many_short_comparisons_need_no_order() {
        let text = "builtins.any (i: { a = 1; b = i; } == { a = 2; b = i; }) (builtins.genList (i: i) 20000)";
        let options = Options { threads: many(2), ..Options::default() };
        assert_eq!(eval_and_count(options, text, true), ("false".into(), false));
    }

    #[test]
    fn a_helper_can_go_deep() {
        let deep = "let f = n: if n == 0 then 0 else 1 + f (n - 1); in map f [ 8000 7000 6000 5000 ]";
        let expected = eval_deep(deep);
        let threads = native::stack::with_stack(1 << 30, move || eval_with_threads(4, deep));
        assert_eq!(threads, expected);
    }

    #[test]
    fn a_chain_that_helpers_evaluate_is_too_deep_for_nix() {
        let chain = "let xs = builtins.genList (i: if i == 0 then 0 else builtins.elemAt xs (i - 1) + 1) 9000;
            in builtins.genList (i: builtins.elemAt xs (8999 - i * 10)) 900";
        let threads = native::stack::with_stack(1 << 30, move || eval_with_threads(8, chain));
        assert_eq!(threads, "error: stack overflow; max-call-depth exceeded");
    }

    #[test]
    fn helpers_end_if_everything_is_too_deep() {
        let chain = |count: u32| {
            format!(
                "let drvs = builtins.genList (i: derivation {{
                   name = \"n${{toString i}}\"; system = \"s\"; builder = \"/b\";
                   needs = builtins.genList (k: builtins.elemAt drvs (i - 1 - k)) (if i < 5 then i else 5);
                 }}) {count};
                 in builtins.stringLength (builtins.elemAt drvs ({count} - 1)).drvPath"
            )
        };
        // Nix can evaluate 3332 of them.
        for (count, expected) in [(3300, "53"), (5000, "error: stack overflow; max-call-depth exceeded")] {
            let result = native::stack::with_stack(1 << 30, move || eval_with_threads(8, &chain(count)));
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn a_text_shows_what_nix_has_evaluated() {
        let options = || Options { threads: many(4), ..Options::default() };
        for (body, can_start_again) in [
            ("let l = map work [ 1 2 3 4 ]; in builtins.deepSeq l { inherit l; a = work 5; b = [ (work 6) ]; }", false),
            (
                "let l = map work [ 1 2 3 4 ]; in [ (builtins.tryEval (builtins.deepSeq [ (throw \"x\") l ] 1)).success l ]",
                true,
            ),
            ("let l = map work [ 1 2 3 4 ]; in builtins.seq (builtins.any (x: x > 0) l) l", true),
        ] {
            let text = format!("let {WORK} in {body}");
            let expected = eval_as(Options::default(), &text, false);
            assert!(expected.contains("CODE"), "{expected}");
            for _ in 0..10 {
                assert!(can_start_again || !eval_and_count(options(), &text, false).1);
                assert_eq!(eval_as_program(options(), &text, false), expected);
            }
        }
    }

    #[test]
    fn a_caught_error_that_comes_again_needs_the_order() {
        let options = || Options { threads: many(4), ..Options::default() };
        let start = "let many = builtins.deepSeq (builtins.genList (i: i + 1) 9) 1;
            bad = builtins.toJSON (throw \"x\"); try = builtins.tryEval (builtins.getEnv bad); in";
        // The second pass keeps the list, and with it `try`.
        let again = format!("{start} [ many (if try.success then 1 else builtins.stringLength bad) ]");
        assert_eq!(eval_and_count(options(), &again, true), ("error: x".into(), true));
        let other = format!("{start} [ many (if try.success then 1 else throw \"y\") ]");
        assert_eq!(eval_and_count(options(), &other, true), ("error: y".into(), false));
    }

    #[test]
    fn what_a_try_caught_does_not_run_again() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let list = vm.eval_text(
            b"let many = builtins.deepSeq (builtins.genList (i: i + 1) 9) 1; x = throw \"x\"; in
              [ (builtins.seq many (builtins.tryEval x).success) (builtins.seq many (throw \"y\")) x ]",
            b"/",
        );
        let list = vm.forced(list).expect("a list");
        let [caught, other, x] = [0, 1, 2].map(|i| vm.heap.item(list, i));
        let state = |x| unsafe { read_pair(at(x)) }.0;
        assert!(vm.forced(caught).is_ok() && vm.forced(other).is_err());
        assert!(vm.go_alone() && vm.forced(other).is_err());
        assert_ne!(state(x), state::FAILED);
        vm.go_together(many(4));
        assert_eq!(state(x), state::FAILED);
        // Its error is not complete, so only a new start can show it.
        assert!(vm.forced(x).is_err() && vm.has_second_pass() && vm.go_alone());
        assert!(vm.forced(x).is_err() && vm.needs_order());
    }

    #[test]
    fn a_value_can_contain_itself() {
        let set = "let s = { a = s; b = s; c = { inherit s; again = s; }; }; in";
        assert_eq!(eval_with_threads(4, &format!("{set} builtins.deepSeq s 1")), "1");
        let list = "let l = [ l l l l l l ]; in";
        assert_eq!(eval_with_threads(4, &format!("{list} builtins.deepSeq l 1")), "1");
        let text = format!("{list} builtins.tryEval (builtins.toJSON [ (throw \"x\") l l ])");
        assert_eq!(eval_with_threads(4, &text), "{ success = false; value = false; }");
    }

    #[test]
    fn one_thread_alone_knows_the_order() {
        let options = |threads| Options { threads, ..Options::default() };
        for (text, strict) in [
            ("let s = { a = 1 + 1; b = 2; }; in builtins.seq s.a s", false),
            ("{ a = throw \"a\"; b = throw \"b\"; } == { b = 1; a = 2; }", true),
        ] {
            let one = eval_and_count(options(Settings::with_threads(1)), text, strict);
            assert_eq!(eval_and_count(options(Settings::with_threads(8)), text, strict), one, "{text}");
        }
    }

    #[test]
    fn the_tasks_of_a_failed_evaluation_end() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let text = format!(
            "let {WORK} endless = builtins.genericClosure {{ startSet = [ {{ key = 0; }} ]; operator = e: [ {{ key = e.key + 1; }} ]; }};
            in builtins.tryEval (builtins.deepSeq [ (builtins.seq (work 1) (throw \"x\")) endless [ endless (work 2) ] ] 1)"
        );
        let cell = vm.eval_text(text.as_bytes(), b"/");
        assert!(vm.forced(cell).is_ok());
        while !vm.par.team.is_idle() {
            std::thread::yield_now();
        }
    }

    #[test]
    fn nobody_works_after_wait_idle() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let endless = "let forever = i: forever (i + 1); in
            builtins.tryEval (builtins.deepSeq [ (throw \"x\") (forever 1) (forever 2) (forever 3) ] 1)";
        for _ in 0..3 {
            let cell = vm.eval_text(endless.as_bytes(), b"/");
            assert!(vm.forced(cell).is_ok());
            par::wait_idle(&mut vm);
            assert!(vm.par.team.is_idle());
        }
    }

    #[test]
    fn two_cells_for_the_main_thread_end_the_wait() {
        let (_lock, mut vm) = vm_with(Options { threads: many(3), ..Options::default() });
        let work = "n: foldl' (a: b: a + b) n (genList (x: x) 20000)";
        let text = format!("with builtins; [ (trace 1 1) (trace 2 2) ] ++ genList ({work}) 1000");
        let list = vm.eval_text(text.as_bytes(), b"/");
        let list = vm.forced(list).unwrap();
        let cells: Vec<Word> = (0..vm.length(list)).map(|i| vm.heap.item(list, i)).collect();
        let open = vm.settle(&cells).places;
        assert_eq!((&open[..2], vm.par.asked), (&[0, 1][..], 1));
        assert!(open.len() > 900, "{} cells are open", open.len());
        par::wait_idle(&mut vm);
    }

    /// The text for cells that each make so many lists of 3.6 MB. After about 9 of them, a helper rests.
    fn large_cells(count: u32, lists: u32) -> String {
        let work = format!("n: foldl' (sum: i: sum + length (long ++ [ i ])) n (genList (x: x) {lists})");
        format!("(let long = genList (x: x) 900000; in seq (length long) (genList ({work}) {count}))")
    }

    fn cells_of(vm: &mut Vm, text: &str) -> Vec<Word> {
        let list = vm.eval_text(format!("with builtins; {text}").as_bytes(), b"/");
        let list = vm.forced(list).unwrap();
        (0..vm.length(list)).map(|i| vm.heap.item(list, i)).collect()
    }

    #[test]
    fn no_helper_rests_with_a_cell_that_the_main_thread_waits_for() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let cells = cells_of(&mut vm, &format!("[ (length [ 1 ] == 2) ] ++ {}", large_cells(4, 10)));
        assert_eq!((vm.settle(&cells).places, vm.par.asked), (vec![], 1));
        par::wait_idle(&mut vm);
    }

    #[test]
    fn a_question_has_helpers_that_never_rest_with_other_tasks() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let large = cells_of(&mut vm, &large_cells(60, 40));
        let list = vm.heap.list(&large);
        for i in 0..large.len() as u32 {
            vm.par.team.push(Task::new(How::Value, list, i..i + 1));
        }
        for asked in 1..6 {
            std::thread::sleep(Duration::from_millis(200));
            let cells = cells_of(&mut vm, "genList (n: length (genList (k: n + k) 1000)) 20");
            assert_eq!((vm.settle(&cells).places, vm.par.asked), (vec![], asked));
        }
        vm.par.team.drop_tasks(0);
        par::wait_idle(&mut vm);
    }

    #[test]
    fn one_thread_alone_has_clean_words_after_its_end() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let text = "builtins.deepSeq (builtins.genList (i: [ i ]) 2000) (throw \"x\")";
        let cell = vm.eval_text(text.as_bytes(), b"/");
        assert!(vm.forced(cell).is_err());
        par::wait_idle(&mut vm);
        // An earlier collection leaves such words in the parts that nobody has now.
        let end = (Part::Objects.first() + Part::Objects.taken()) as *mut [u32; 8];
        // SAFETY: the heap has room there, and no thread uses it.
        unsafe { end.write([7; 8]) };
        Part::Objects.note_old(end as usize + size_of_val(unsafe { &*end }));
        assert!(vm.go_alone());
        assert_eq!(unsafe { (end.read(), at(vm.heap.own_ends().objects).cast::<[u32; 8]>()) }, ([0; 8], end));
    }
}
