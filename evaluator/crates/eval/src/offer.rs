//! Work for the helper threads: cells that the main thread is about to force.

use std::sync::Arc;
use std::thread::Builder;
use std::time::Instant;

use native::host::Seat;
use native::near::Processors;

use crate::ahead;
use crate::collect::Held;
use crate::error::{Class, Failed};
use crate::heap::{at, read_shared, state};
use crate::par::costs::{self, cost_of};
use crate::par::{self, Helper, How, LARGE, Task, Work};
use crate::run::{Args, NATIVE_STACK};
use crate::sym;
use crate::sys::room_for;
use crate::vm::Vm;
use crate::word::*;

/// A helper goes so deep into a value.
const MAX_LEVELS: u32 = 20;
/// The items of a longer list are work for more than one helper.
const FEW_ITEMS: usize = 4;
/// Perhaps nobody needs a cell that no helper can end between two pauses.
const MOST_STOPS: u32 = 8;
/// A task that costs little is given away one time in so many. Then the thread knows if that is still right.
const CHANCE: u32 = 512;
/// A thread looks for a task so many times before it sleeps.
const LOOKS: u32 = 400;
const LARGE_SET: u32 = 1000;
/// A helper looks at so many cells before it gives a task away. This takes less than 1 ms.
const MOST_LOOKS: usize = 1 << 13;

/// See `Vm::calls`.
#[derive(Clone, Copy)]
pub(crate) struct Calls {
    /// The place of the function and of the list among the arguments of a builtin.
    args: Args,
    /// With several threads, a thunk for each call.
    made: Option<Word>,
}

impl Held for Calls {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        self.made.places(add);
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

    /// The same for the outermost set or list of the result, whose parts can be large: see `par/results.rs`.
    pub(crate) fn offer_results(&mut self, value: Word, how: How) {
        if !par::is_on() {
            return;
        }
        let task = match self.is_set(value) {
            true => {
                let (shape, size) = (self.shape_of(value), self.set_size(value));
                self.waiting(value, size, how, |vm, i| vm.nth_by_name(value, shape, i).1)
            }
            false => self.waiting_items(value, how),
        };
        let Some(task) = task else { return };
        let calls = self.active_calls();
        if !self.par.team.open_results(Task { calls, ..task }) {
            return self.offer(task);
        }
        self.par.offered = self.par.offered.saturating_add(task.end - task.next);
        if self.par.offered >= self.par.team.settings.start {
            self.start_for_task();
        }
    }

    /// The main thread comes to the result `i`.
    pub(crate) fn pass_result(&mut self, whole: Word, i: u32) {
        if !par::is_on() {
            return;
        }
        let cell = match self.is_set(whole) {
            true => {
                let shape = self.shape_of(whole);
                self.nth_by_name(whole, shape, i).1
            }
            false => self.heap.item(whole, i as usize),
        };
        let is_new = is_thunk(cell) && self.heap.done(cell).is_none() && !self.is_running(cell);
        let is_full = self.par.team.pass_result(i, is_new);
        self.look_between_results(is_full);
    }

    /// The main thread has all results, or an error.
    pub(crate) fn close_results(&mut self) {
        if par::is_on() {
            self.par.team.close_results();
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
        self.waiting(set, size, how, |vm, i| vm.slot_of(set, i, how))
    }

    /// The cells of a large set come in the order in which the main thread needs them. So it soon uses what a helper has made, and
    /// the helpers do not come to their limit of memory. In a small set, that order would make a NixOS system 10 % slower: the main
    /// thread meets the helpers at each cell.
    #[inline(always)]
    fn slot_of(&mut self, set: Word, i: u32, how: How) -> Word {
        if how == How::Json && self.set_size(set) >= LARGE_SET {
            let shape = self.shape_of(set);
            return self.nth_by_name(set, shape, i).1;
        }
        self.slot(set, i)
    }

    /// The cells from the second one with work to the last one. The caller takes the first one.
    fn waiting(&mut self, source: Word, count: u32, how: How, cell: impl Fn(&mut Vm, u32) -> Word) -> Option<Task> {
        let (mut found, mut next, mut end, mut all) = (0, 0, 0, 0);
        let mut looks = if self.is_helper() { MOST_LOOKS } else { usize::MAX };
        for i in 0..count {
            if looks == 0 {
                end = count;
                break;
            }
            let cell = cell(self, i);
            let cost = self.work_of(cell, how, 0, &mut looks);
            if cost > 0 {
                found += 1;
                if found == 2 {
                    next = i;
                }
                if found > 1 {
                    all = u32::saturating_add(all, cost);
                }
                end = i + 1;
            }
        }
        (found > 1 && self.is_enough(all, found - 1)).then_some(Task::new(how, source, next..end))
    }

    /// Whether a task with this cost and so many cells is worth a question to another thread.
    fn is_enough(&mut self, cost: u32, cells: u32) -> bool {
        cost >= costs::LEAST.max(cells.saturating_mul(costs::LEAST_CELL)) || {
            self.par.small += 1;
            self.par.small.is_multiple_of(CHANCE)
        }
    }

    /// The cost of the work of a cell that nobody does yet. Most cells of a derivation have none.
    fn work_of(&mut self, cell: Word, how: How, level: u32, looks: &mut usize) -> u32 {
        *looks = looks.saturating_sub(1);
        let mut value = cell;
        if is_thunk(cell) {
            // SAFETY: the address of a thunk.
            let (state, second) = unsafe { read_shared::<true>(at(cell)) };
            match state & 3 {
                state::DONE => value = second,
                state::BUSY => return 0,
                _ => return self.heap.code_of(cell).map_or(costs::HIGH, cost_of),
            }
        }
        if how == How::Value || !is_obj(value) {
            return 0;
        }
        if self.heap.is_list(value) {
            if level > 1 {
                return costs::HIGH;
            }
            let mut all = 0;
            for i in 0..self.length(value) {
                all += self.work_of(self.heap.item(value, i), how, level + 1, looks);
                if all >= costs::LEAST || *looks == 0 {
                    break;
                }
            }
            return all;
        }
        if !self.is_set(value) {
            return 0;
        }
        if how == How::Deep {
            return costs::HIGH;
        }
        match self.get(value, sym::OUT_PATH) {
            // It can be the set itself.
            Some(_) if level > 1 => costs::HIGH,
            Some(path) => self.work_of(path, how, level + 1, looks),
            None if how == How::Json => costs::HIGH,
            None => 0,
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

    /// `calls` is not good any more after it, if it runs in `Vm::opened`.
    #[inline(always)]
    pub(crate) fn do_call(&mut self, calls: Calls, i: usize) -> Result<Word, Failed> {
        match calls.made {
            Some(made) => self.forced(self.heap.item(made, i)),
            None => self.called(self.arg(calls.args, 0), &[self.item_of(&calls, i)]),
        }
    }

    #[inline(never)]
    fn offer_calls(&mut self, function: Word, list: Word) -> Option<Word> {
        let count = self.length(list);
        if count < 2 || is_builtin(function) || self.is_helper() && count > MOST_LOOKS {
            return None;
        }
        let cost = self.heap.code_of_function(function).map_or(costs::HIGH, cost_of);
        if !self.is_enough(cost.saturating_mul(count as u32 - 1), count as u32 - 1) {
            return None;
        }
        let made = self.heap.list_of(count, |heap, i| heap.app(function, &[heap.item(list, i)]));
        self.offer(Task::new(How::Value, made, 1..count as u32));
        Some(made)
    }

    fn offer(&mut self, task: Task) {
        if self.is_worth(&task) {
            let calls = self.active_calls();
            let root = self.heap.root;
            self.par.team.push(Task {
                calls,
                is_far: ahead::is_far(root),
                root,
                order: ahead::order_for_tasks(root),
                ..task
            });
            self.start_for_task();
        }
    }

    /// As `offer`, for what the caller needs before all that waits already.
    pub(crate) fn offer_first(&mut self, task: Task) {
        if self.is_worth(&task) {
            let calls = self.active_calls();
            self.par.team.push_first(Task { calls, ..task });
            self.start_for_task();
        }
    }

    fn is_worth(&mut self, task: &Task) -> bool {
        if self.par.team.is_too_deep() {
            return false;
        }
        let start = self.par.team.settings.start;
        if self.par.offered < start && !self.is_helper() {
            // A small evaluation ends before a helper can start.
            self.par.offered += task.end - task.next;
        }
        self.par.offered >= start || self.is_helper()
    }

    /// Lets another thread do something that needs no `Vm`. Perhaps nobody does it.
    pub(crate) fn offer_work(&mut self, work: Work) {
        self.par.team.push_work(work);
        self.start_for_task();
    }

    fn start_for_task(&mut self) {
        if !self.is_helper() || self.par.team.has_open_turn() {
            self.start_helpers();
        }
    }

    /// Without a new thread, the others do the work.
    #[cold]
    pub(crate) fn start_helpers(&mut self) {
        while self.start_helper() {}
    }

    /// Starts one more helper if it is of use.
    pub(crate) fn start_helper(&mut self) -> bool {
        let Some(number) = self.par.team.needs_helper() else { return false };
        if number == 1 {
            let most = self.par.team.settings.most as usize;
            self.par.near = Processors::near().filter(|near| near.count >= most);
            self.note_first_helper();
            self.note_first_helper_in_ranks();
        }
        let near = self.par.near;
        self.code.share();
        let Ok(vm) = self.for_helper(number) else { return false };
        let mut vm = Box::new(vm);
        let (seat, address) = (Arc::new(Seat::default()), &raw mut *vm);
        let (own_seat, vm) = (seat.clone(), Moved(vm));
        let body = move || {
            let Moved(mut vm) = { vm };
            own_seat.sit(par::holds_no_lock);
            native::fault::use_signal_stack();
            vm.watch_limit();
            vm.start_as_helper();
            if let Some(near) = near {
                near.stay();
            }
            vm.help();
            native::host::unwatch(vm.par.me);
        };
        let Ok(thread) = Builder::new().stack_size(room_for(NATIVE_STACK)).spawn(body) else { return false };
        self.par.team.add_helper(number, Helper { thread, seat, vm: address });
        true
    }

    /// The life of a helper thread.
    fn help(&mut self) {
        let mut turn = self.par.team.sleep_idle(None);
        while let Some(area) = turn {
            self.set_area(area);
            self.forget_before_pause();
            while let Some(task) = self.next_task() {
                if self.par.team.has_open_turn() {
                    self.start_helpers();
                }
                ahead::pace::note(true);
                self.do_task(task);
                ahead::pace::note(false);
                if self.par.team.is_over_width() {
                    break;
                }
                if !self.par.team.has_ready() || self.par.team.is_asking() {
                    continue;
                }
                let area = self.take_area();
                let Some(area) = self.par.team.give_way(area) else { return };
                self.set_area(area);
                self.forget_before_pause();
            }
            let area = self.take_area();
            turn = self.par.team.sleep_idle(Some(area));
        }
    }

    fn next_task(&mut self) -> Option<Task> {
        for _ in 0..LOOKS {
            match self.par.team.take() {
                Some(task) => {
                    if let Some(part) = self.part_of(task) {
                        return Some(part);
                    }
                }
                None => std::hint::spin_loop(),
            }
        }
        None
    }

    /// The cells of a task for this thread. The rest goes back to the queue, without the cells at both ends that need nobody.
    /// Most cells of a task are done when a helper comes to them, and this look at them needs no lock.
    fn part_of(&mut self, mut task: Task) -> Option<Task> {
        if task.how == How::Work || task.is_asked || task.is_far {
            return Some(task);
        }
        let mut looks = MOST_LOOKS;
        task.next = (task.next..task.end).find(|&i| looks == 0 || self.needs_help(&task, i, &mut looks))?;
        while looks > 0 && task.end > task.next + 1 && !self.needs_help(&task, task.end - 1, &mut looks) {
            task.end -= 1;
        }
        let end = task.end.min(task.next + self.par.team.settings.batch);
        if end < task.end {
            self.par.team.give_back(Task { next: end, stops: 0, ..task });
        }
        Some(Task { end, ..task })
    }

    fn needs_help(&mut self, task: &Task, i: u32, looks: &mut usize) -> bool {
        let cell = self.cell_of(task, i);
        self.work_of(cell, task.how, 0, looks) > 0
    }

    fn cell_of(&mut self, task: &Task, i: u32) -> Word {
        match self.is_set(task.source) {
            true if task.is_result => {
                let shape = self.shape_of(task.source);
                self.nth_by_name(task.source, shape, i).1
            }
            true => self.slot_of(task.source, i, task.how),
            false => self.heap.item(task.source, i as usize),
        }
    }

    fn do_task(&mut self, mut task: Task) {
        if task.how == How::Work {
            return ahead::for_others(|| self.par.team.do_work());
        }
        self.set_calls_before(task.calls);
        self.par.has_small_result = false;
        self.heap.start_task();
        let given = self.par.team.given();
        if task.is_asked {
            return self.do_asked(task, given);
        }
        let mut start = Instant::now();
        let (mut ended, mut bytes) = (0, 0);
        for i in task.next..task.end {
            if self.par.team.is_too_deep() {
                break;
            }
            self.par.team.start_cell();
            if self.par.team.must_stop() {
                self.par.team.put_back(Task { next: i, ..task });
                break;
            }
            self.par.start_task();
            self.par.has_small_result = task.is_result && !task.is_far;
            let is_root = task.giver.is_main();
            self.heap.root =
                if is_root { ahead::start_root(self.par.me, task.order_at(i), task.is_far) } else { task.root };
            let cell = self.cell_of(&task, i);
            let code = self.heap.code_of(cell);
            let is_done = self.is_running(cell) || self.help_with(cell, task.how, 0).is_ok();
            let has_grown = task.is_result && !task.is_far && !self.par.has_small_result;
            task.is_far |= has_grown || ahead::is_far(self.heap.root);
            let has_new_value = is_done && is_thunk(cell);
            let (lost, pieces) = self.heap.end_pieces(has_new_value, is_root && ahead::has_parts(self.heap.root));
            ahead::note_lost(self.heap.root, is_done, lost);
            if is_root {
                ahead::end_root(self.heap.root, cell, pieces);
            } else if let Some(pieces) = pieces {
                ahead::end_part(self.heap.root, pieces);
            }
            self.heap.root = 0;
            if is_done && let Some(code) = code {
                let now = Instant::now();
                costs::note_cost(code, now - start);
                start = now;
            }
            if !is_done && self.error.current.class == Class::Recursion {
                self.par.team.note_too_deep();
            }
            if !is_done && self.par.team.is_pausing() {
                if task.is_result && task.is_far {
                    self.par.team.note_lost_result(&task);
                }
                self.put_rest_back(&task, i);
                break;
            }
            if !is_done && task.is_result && self.par.stopped && (task.is_far || self.heap.task_bytes() >= LARGE) {
                if task.is_far {
                    self.par.team.rest_results();
                }
                self.put_rest_back(&task, i);
                break;
            }
            bytes = self.heap.task_bytes();
            self.heap.start_task();
            ended += 1;
            if has_grown {
                if i + 1 < task.end {
                    self.par.team.put_back(Task { next: i + 1, stops: 0, ..task });
                }
                break;
            }
        }
        if self.par.team.is_task_over() {
            self.par.team.drop_tasks(given);
        }
        if task.is_result {
            self.par.team.end_result(&task, ended, bytes);
        }
    }

    /// The one cell of a task of `Vm::settle`.
    fn do_asked(&mut self, task: Task, given: u32) {
        self.par.start_task();
        self.heap.root = 0;
        let cell = self.heap.item(task.source, task.next as usize);
        let (is_decided, has_value, is_thrown) = match self.forced(cell) {
            Ok(value) => (value == FALSE, true, false),
            // Only the main thread can do it.
            Err(Failed) if self.par.stopped => (false, false, false),
            Err(Failed) => (true, false, self.error.current.class.is_caught()),
        };
        if self.par.team.is_task_over() {
            self.par.team.drop_tasks(given);
        }
        self.par.team.answer_asked(is_decided, has_value, is_thrown);
    }

    /// The task has to wait in the middle of its cell `i`.
    fn put_rest_back(&mut self, task: &Task, i: u32) {
        let stops = 1 + if i == task.next { task.stops } else { 0 };
        let rest = match stops < MOST_STOPS {
            true => Task { next: i, stops, ..*task },
            false => Task { next: i + 1, stops: 0, ..*task },
        };
        if rest.next < rest.end {
            self.par.team.put_back(rest);
        }
    }

    /// Whether another thread has this cell already.
    fn is_running(&self, cell: Word) -> bool {
        // SAFETY: the address of a thunk.
        is_thunk(cell) && unsafe { par::read(at(cell)) } & 3 == state::BUSY
    }

    fn help_with(&mut self, cell: Word, how: How, level: u32) -> Result<(), Failed> {
        let value = self.forced(cell)?;
        self.heap.start_cell();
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
        self.ask_names_of(value)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{many, vm_with};
    use crate::vm::Options;

    #[test]
    fn a_stopped_task_goes_on_with_the_same_cell() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        vm.par.team.push(Task::new(How::Value, 1, 0..5));
        let task = vm.par.team.take().expect("a task");
        vm.put_rest_back(&task, 2);
        let mut places = Vec::new();
        while let Some(rest) = vm.par.team.take() {
            places.push((rest.next, rest.stops));
            vm.put_rest_back(&rest, rest.next);
        }
        let same = |cell| (1..MOST_STOPS).map(move |stops| (cell, stops));
        let first = |cell| same(cell).chain([(cell + 1, 0)]);
        assert_eq!(places, first(2).chain(first(3)).chain(same(4)).collect::<Vec<_>>());
    }
}
