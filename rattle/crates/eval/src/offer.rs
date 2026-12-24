//! Work for the helper threads: cells that the main thread is about to force.

use std::thread::Builder;

use crate::collect::Held;
use crate::error::Failed;
use crate::heap::{at, read_shared, state};
use crate::par::{self, How, Task};
use crate::run::Args;
use crate::sym;
use crate::team::NATIVE_STACK;
use crate::vm::Vm;
use crate::word::*;

/// A helper goes so deep into a value.
const MAX_LEVELS: u32 = 20;
/// The items of a longer list are work for more than one helper.
const FEW_ITEMS: usize = 4;
/// Perhaps nobody needs a cell that no helper can end between two pauses.
const MOST_STOPS: u32 = 8;
/// A thread looks for a task so many times before it sleeps.
const LOOKS: u32 = 400;

/// See `Vm::calls`.
pub(crate) struct Calls {
    /// The place of the function and of the list among the arguments of a builtin.
    args: Args,
    /// With several threads, a thunk for each call.
    made: Option<Word>,
}

impl Held for Calls {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        self.made.iter_mut().for_each(|made| add(made));
    }
}

impl Vm {
    /// Lets the helpers force the items of a list that the caller is about to force, first to last.
    #[inline(always)]
    pub(crate) fn offer_items(&mut self, list: Word, how: How) {
        if par::is_on()
            && let Some(task) = self.waiting_items(list, how)
            && self.is_new_walk(list, how)
        {
            self.offer(task);
        }
    }

    /// The same for all slots of a set.
    #[inline(always)]
    pub(crate) fn offer_slots(&mut self, set: Word, how: How) {
        if par::is_on()
            && let Some(task) = self.waiting_slots(set, how)
            && self.is_new_walk(set, how)
        {
            self.offer(task);
        }
    }

    /// See `Team::is_new_walk`. The other tasks do not go into a value.
    fn is_new_walk(&mut self, value: Word, how: How) -> bool {
        !matches!(how, How::Deep | How::Json) || self.par.team.is_new_walk(value)
    }

    #[inline(never)]
    fn waiting_items(&mut self, list: Word, how: How) -> Option<Task> {
        self.waiting(list, self.length(list) as u32, how, |vm, i| vm.heap.item(list, i as usize))
    }

    #[inline(never)]
    fn waiting_slots(&mut self, set: Word, how: How) -> Option<Task> {
        let size = self.set_size(set);
        self.waiting(set, size, how, |vm, i| vm.slot(set, i))
    }

    /// The cells from the second one with work to the last one. The caller takes the first one.
    fn waiting(&mut self, source: Word, count: u32, how: How, cell: impl Fn(&mut Vm, u32) -> Word) -> Option<Task> {
        let (mut found, mut next, mut end) = (0, 0, 0);
        for i in 0..count {
            let cell = cell(self, i);
            if self.has_work(cell, how, 0) {
                found += 1;
                if found == 2 {
                    next = i;
                }
                end = i + 1;
            }
        }
        (found > 1).then_some(Task { how, source, next, end, calls: 0, stops: 0 })
    }

    /// Whether a cell has work that nobody does yet. Most cells of a derivation have none.
    fn has_work(&mut self, cell: Word, how: How, level: u32) -> bool {
        let mut value = cell;
        if is_thunk(cell) {
            // SAFETY: the address of a thunk.
            let (state, second) = unsafe { read_shared::<true>(at(cell)) };
            match state & 3 {
                state::DONE => value = second,
                state::BUSY => return false,
                _ => return true,
            }
        }
        if how == How::Value || !is_obj(value) {
            return false;
        }
        if self.heap.is_list(value) {
            return level > 1
                || (0..self.length(value)).any(|i| self.has_work(self.heap.item(value, i), how, level + 1));
        }
        if !self.is_set(value) {
            return false;
        }
        if how == How::Deep {
            return true;
        }
        match self.get(value, sym::OUT_PATH) {
            // It can be the set itself.
            Some(path) => level > 1 || self.has_work(path, how, level + 1),
            None => how == How::Json,
        }
    }

    /// Prepares the calls of a function with each item of a list, which the caller is about to do in this order. Both are the
    /// first two arguments of a builtin from now on, so the caller needs no other copy of them.
    #[inline(always)]
    pub(crate) fn calls(&mut self, args: Args, function: Word, list: Word) -> Calls {
        self.set_arg(args, 0, function);
        self.set_arg(args, 1, list);
        let made = if par::is_on() { self.offer_calls(function, list) } else { None };
        Calls { args, made }
    }

    /// The item for a call.
    #[inline(always)]
    pub(crate) fn item_of(&self, calls: &Calls, i: usize) -> Word {
        self.heap.item(self.arg(calls.args, 1), i)
    }

    #[inline(always)]
    pub(crate) fn do_call(&mut self, calls: &Calls, i: usize) -> Result<Word, Failed> {
        match calls.made {
            Some(made) => self.forced(self.heap.item(made, i)),
            None => self.called(self.arg(calls.args, 0), &[self.item_of(calls, i)]),
        }
    }

    #[inline(never)]
    fn offer_calls(&mut self, function: Word, list: Word) -> Option<Word> {
        let count = self.length(list);
        if count < 2 || is_builtin(function) {
            return None;
        }
        let made = self.heap.list_of(count, |heap, i| heap.app(function, &[heap.item(list, i)]));
        self.offer(Task { how: How::Value, source: made, next: 1, end: count as u32, calls: 0, stops: 0 });
        Some(made)
    }

    fn offer(&mut self, task: Task) {
        let start = self.par.team.settings.start;
        if self.par.offered < start && !self.is_helper() {
            // A small evaluation ends before a helper can start.
            self.par.offered += task.end - task.next;
            if self.par.offered < start {
                return;
            }
        }
        let calls = self.active_calls();
        self.par.team.push(Task { calls, ..task });
        if !self.is_helper() {
            self.start_helpers();
        }
    }

    /// Without a new thread, the others do the work.
    fn start_helpers(&mut self) {
        while let Some(number) = self.par.team.needs_helper() {
            let Ok(vm) = self.for_helper(number) else { return };
            let vm = Moved(Box::new(vm));
            let body = move || {
                let Moved(vm) = { vm };
                native::fault::use_signal_stack();
                vm.help();
            };
            let Ok(thread) = Builder::new().stack_size(NATIVE_STACK).spawn(body) else { return };
            self.par.team.add_helper(thread);
        }
    }

    /// The life of a helper thread.
    fn help(mut self: Box<Vm>) {
        let mut turn = self.par.team.sleep_idle(None);
        while let Some(area) = turn {
            self.heap.set_area(area);
            self.forget_before_pause();
            while let Some(task) = self.next_task() {
                self.do_task(task);
                let area = self.heap.take_area();
                let Some(area) = self.par.team.give_way(area) else { return };
                self.heap.set_area(area);
                self.forget_before_pause();
            }
            let area = self.heap.take_area();
            turn = self.par.team.sleep_idle(Some(area));
        }
    }

    fn next_task(&mut self) -> Option<Task> {
        for _ in 0..LOOKS {
            if let Some(task) = self.par.team.take() {
                return Some(task);
            }
            std::hint::spin_loop();
        }
        None
    }

    fn do_task(&mut self, task: Task) {
        self.set_calls_before(task.calls);
        for i in task.next..task.end {
            if self.par.team.must_stop() {
                return self.par.team.put_back(Task { next: i, ..task });
            }
            self.par.start_task();
            let cell = match self.is_set(task.source) {
                true => self.slot(task.source, i),
                false => self.heap.item(task.source, i as usize),
            };
            if !self.is_running(cell) && self.help_with(cell, task.how, 0).is_err() && self.par.team.is_pausing() {
                let stops = 1 + if i == task.next { task.stops } else { 0 };
                let rest = match stops < MOST_STOPS {
                    true => Task { next: i, stops, ..task },
                    false => Task { next: i + 1, stops: 0, ..task },
                };
                if rest.next < rest.end {
                    self.par.team.put_back(rest);
                }
                return;
            }
        }
    }

    /// Whether another thread has this cell already.
    fn is_running(&self, cell: Word) -> bool {
        // SAFETY: the address of a thunk.
        is_thunk(cell) && unsafe { par::read(at(cell)) } & 3 == state::BUSY
    }

    fn help_with(&mut self, cell: Word, how: How, level: u32) -> Result<(), Failed> {
        let value = self.forced(cell)?;
        if how == How::Value || level > MAX_LEVELS {
            return Ok(());
        }
        if self.par.team.must_stop() {
            return Err(Failed);
        }
        if self.heap.is_list(value) {
            let count = self.length(value);
            if count > 1 && !self.is_new_walk(value, how) {
                return Ok(());
            }
            if count > FEW_ITEMS
                && let Some(task) = self.waiting_items(value, how)
            {
                self.offer(task);
            }
            return (0..count).try_for_each(|i| self.help_with(self.heap.item(value, i), how, level + 1));
        }
        if !self.is_set(value) {
            return Ok(());
        }
        if how != How::Deep {
            if self.get(value, sym::TO_STRING).is_some() {
                return Ok(());
            }
            if let Some(path) = self.get(value, sym::OUT_PATH) {
                return self.help_with(path, how, level + 1);
            }
            if how == How::Text {
                return Ok(());
            }
        }
        if !self.is_new_walk(value, how) {
            return Ok(());
        }
        if let Some(task) = self.waiting_slots(value, how) {
            self.offer(task);
        }
        for i in 0..self.set_size(value) {
            let cell = self.slot(value, i);
            self.help_with(cell, how, level + 1)?;
        }
        Ok(())
    }
}

/// The evaluator of a new thread. Its pointers go to its own stacks and to the heap, which all threads share.
struct Moved(Box<Vm>);

// SAFETY: nobody else has it. `par.rs` has the rules for what it shares.
unsafe impl Send for Moved {}
