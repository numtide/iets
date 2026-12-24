//! Which threads run, and the cells that wait for a helper.
//!
//! There are more threads than may run at the same time, because some of them wait for a thunk of another one. A thread that
//! may run has a turn, and with it a part of the heap. A thread that waits or has no task gives both away.

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;

use native::park::Parker;

use super::{MAX_THREADS, Shared, WAITED, is_busy, owner_of};
use crate::heap::{Area, at, state};
use crate::word::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settings {
    /// How many threads run at the same time, for one result and for a set of many.
    pub width: u32,
    pub most: u32,
    /// How many threads can exist beside those.
    pub spare: u32,
    /// How many cells a helper takes at once.
    pub batch: u32,
    /// How many cells the main thread gives away before it starts the helpers.
    pub start: u32,
}

impl Settings {
    /// 8 threads make one NixOS system 15 to 20 % faster than 4 do, for 3 to 17 % more processor time and 6 % more memory.
    pub fn for_processors(count: usize) -> Settings {
        Settings::with_threads(count.min(8) as u32)
    }

    pub fn with_threads(count: u32) -> Settings {
        let count = count.clamp(1, MAX_THREADS as u32 - 8);
        // With 24, one system needs 15 % more memory, and no less time.
        let spare = (count + 4).min(24).min(MAX_THREADS as u32 - count);
        Settings { width: count, most: count, spare, batch: 4, start: 100 }
    }
}

/// What a helper does with a cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum How {
    Value,
    /// As a coercion to a string.
    Text,
    Json,
    Deep,
    /// There is no cell, but a `Work`.
    Work,
}

/// Something that needs no `Vm`. False if somebody has done it.
pub type Work = Box<dyn FnOnce() -> bool + Send>;

/// Who gave a task away.
#[derive(Clone, Copy, Default)]
pub struct Giver {
    thread: u32,
    /// How many tasks this thread gave away before.
    number: u32,
}

/// Some cells of a list or of a set, which is a value.
#[derive(Clone, Copy)]
pub struct Task {
    pub how: How,
    pub source: Word,
    pub next: u32,
    pub end: u32,
    /// How many calls Nix has around the cells.
    pub calls: u32,
    pub giver: Giver,
}

impl Task {
    pub fn new(how: How, source: Word, cells: Range<u32>) -> Task {
        Task { how, source, next: cells.start, end: cells.end, calls: 0, giver: Giver::default() }
    }
}

pub enum Waited {
    /// The state of the thunk is another one now.
    Changed,
    /// The owner waits for this thread, or it has left.
    Cycle,
}

/// Who runs. It is behind its lock.
struct Turns {
    width: u32,
    /// How many more threads may run.
    free: u32,
    /// The thunk that a thread waits for, or 0.
    waits: [Word; MAX_THREADS],
    /// Threads that can go on, but too many others run.
    ready: VecDeque<u32>,
    /// Helpers without a task.
    idle: Vec<u32>,
    /// The heap parts of the turns that are free.
    areas: Vec<Area>,
    /// The heap part of a thread that somebody has woken.
    handed: [Option<Area>; MAX_THREADS],
    /// `None`: a thread starts this helper now, or the system refused it.
    helpers: Vec<Option<JoinHandle<()>>>,
    /// A bit for each helper that has left. See `Team::leave`.
    lost: u64,
    /// A bit for each thread with a new turn that still sleeps. See `Team::arrange`.
    woken: u64,
}

/// The cells that wait for a helper.
struct Queue {
    tasks: VecDeque<Task>,
    works: VecDeque<Work>,
    /// How many parts of tasks the helpers have taken.
    taken: u64,
    /// Who gave the last task of each helper.
    givers: [Option<Giver>; MAX_THREADS],
}

impl Queue {
    fn new() -> Queue {
        Queue { tasks: VecDeque::new(), works: VecDeque::new(), taken: 0, givers: [None; MAX_THREADS] }
    }
}

/// Why a helper ends its task, in `Signs::stops`.
mod stop {
    /// Nobody needs the values, or they need too much memory.
    pub const TASK: u32 = 1;
    /// All helpers end their tasks.
    pub const ALL: u32 = 2;
}

/// What a thread reads without a lock.
struct Signs {
    parkers: [Parker; MAX_THREADS],
    /// The number of tasks.
    queued: AtomicU32,
    /// `Turns::free`, or 0 if no helper is idle.
    room: AtomicU32,
    /// `Turns::free`, or 0 if a thread is there that can take a turn.
    open: AtomicU32,
    /// The number of threads in `Turns::ready`.
    ready: AtomicU32,
    /// For each thread, bits of `stop`.
    stops: [AtomicU32; MAX_THREADS],
}

/// The handle of one thread. Thread 0 frees the rest.
pub struct Team {
    me: u32,
    pub settings: Settings,
    /// How many tasks this thread has given away.
    given: u32,
    turns: Shared<Turns>,
    queue: Shared<Queue>,
    /// See `is_new_walk`.
    walked: Shared<HashSet<Word>>,
    /// See `note_caught`.
    caught: Shared<HashSet<Word>>,
    signs: Shared<Signs>,
}

impl Turns {
    /// Lets a thread run that sleeps, with the turn of the caller.
    fn hand(&mut self, thread: u32, area: Area) {
        self.handed[thread as usize] = Some(area);
        self.woken |= 1 << thread;
    }

    /// The caller gives its turn away.
    fn release(&mut self, signs: &Signs, area: Area) {
        self.free += 1;
        self.areas.push(area);
        self.use_free(signs);
    }

    /// Lets threads run as long as there are turns and work.
    fn use_free(&mut self, signs: &Signs) {
        // A thread that adds a task looks at `room` after that. So one of both sees what the other one did.
        self.show(signs);
        while self.free > 0 {
            let next = match self.ready.pop_front() {
                None if signs.queued.load(Ordering::SeqCst) != 0 => self.idle.pop(),
                next => next,
            };
            let Some(next) = next else { break };
            self.start(next);
        }
        self.show(signs);
    }

    fn start(&mut self, thread: u32) {
        self.free -= 1;
        let area = self.areas.pop().unwrap_or_default();
        self.hand(thread, area);
    }

    fn show(&self, signs: &Signs) {
        let (has_idle, has_ready) = (!self.idle.is_empty(), !self.ready.is_empty());
        signs.room.store(if has_idle { self.free } else { 0 }, Ordering::SeqCst);
        signs.open.store(if has_idle || has_ready { 0 } else { self.free }, Ordering::SeqCst);
        signs.ready.store(self.ready.len() as u32, Ordering::SeqCst);
    }

    /// The threads whose thunk is `is_over` can go on. The main thread is the first of them.
    fn end_waits(&mut self, is_over: impl Fn(Word) -> bool) {
        // `helpers` does not have a new thread at once.
        for thread in 0..MAX_THREADS {
            if self.waits[thread] != 0 && is_over(self.waits[thread]) {
                self.waits[thread] = 0;
                if thread == 0 { self.ready.push_front(0) } else { self.ready.push_back(thread as u32) }
            }
        }
    }

    fn is_lost(&self, thread: u32) -> bool {
        self.lost >> thread & 1 == 1
    }

    /// Whether the owner of a thunk waits for `me`, directly or not, or has left.
    fn is_cycle(&self, me: u32, mut thunk: Word) -> bool {
        for _ in 0..MAX_THREADS {
            let state = state_of(thunk);
            if !is_busy(state) {
                return false;
            }
            if owner_of(state) == me || self.is_lost(owner_of(state)) {
                return true;
            }
            thunk = self.waits[owner_of(state) as usize];
            if thunk == 0 {
                return false;
            }
        }
        false
    }
}

impl Team {
    pub fn new(settings: Settings) -> Team {
        let turns = Turns {
            width: settings.width,
            free: settings.width - 1,
            waits: [0; MAX_THREADS],
            ready: VecDeque::new(),
            idle: Vec::new(),
            areas: Vec::new(),
            handed: [const { None }; MAX_THREADS],
            helpers: Vec::new(),
            lost: 0,
            woken: 0,
        };
        let signs = Signs {
            parkers: [const { Parker::new() }; MAX_THREADS],
            queued: AtomicU32::new(0),
            room: AtomicU32::new(0),
            open: AtomicU32::new(0),
            ready: AtomicU32::new(0),
            stops: [const { AtomicU32::new(0) }; MAX_THREADS],
        };
        super::set_on(settings.most > 1);
        Team {
            me: 0,
            settings,
            given: 0,
            turns: Shared::new(turns),
            queue: Shared::new(Queue::new()),
            walked: Shared::new(HashSet::new()),
            caught: Shared::new(HashSet::new()),
            signs: Shared::new(signs),
        }
    }

    pub fn again(&self, helper: u32) -> Team {
        Team {
            me: helper,
            settings: self.settings,
            given: 0,
            turns: self.turns.again(helper),
            queue: self.queue.again(helper),
            walked: self.walked.again(helper),
            caught: self.caught.again(helper),
            signs: self.signs.again(helper),
        }
    }

    /// Whether this helper has to end its task.
    #[inline(always)]
    pub fn must_stop(&self) -> bool {
        self.signs.stops[self.me as usize].load(Ordering::Relaxed) != 0
    }

    /// Makes this helper end its task.
    pub fn stop_task(&self) {
        self.signs.stops[self.me as usize].fetch_or(stop::TASK, Ordering::Relaxed);
    }

    /// Whether the main thread waits for this one, directly or not.
    pub fn has_waiting_main(&self) -> bool {
        let _lock = self.turns.lock();
        let thunk = self.turns.waits[0];
        thunk != 0 && self.turns.is_cycle(self.me, thunk)
    }

    /// How many tasks this thread has given away. See `drop_tasks`.
    pub fn given(&self) -> u32 {
        self.given
    }

    /// Nobody needs the tasks that this thread has given away after the first `kept` ones, because the evaluation that needed
    /// them has failed.
    pub fn drop_tasks(&mut self, kept: u32) {
        if self.given == kept {
            return;
        }
        let me = self.me;
        let is_dropped = |giver: Giver| giver.thread == me && giver.number >= kept;
        let _lock = self.queue.lock();
        let queue = &mut *self.queue;
        queue.tasks.retain(|task| !is_dropped(task.giver));
        self.signs.queued.store(queue.tasks.len() as u32, Ordering::SeqCst);
        for (giver, stops) in queue.givers.iter().zip(&self.signs.stops) {
            if giver.is_some_and(is_dropped) {
                stops.fetch_or(stop::TASK, Ordering::Relaxed);
            }
        }
    }

    /// Changes who runs. The threads that get a turn wake up after the end of the lock, so that they do not wait for it.
    fn arrange<T>(&mut self, change: impl FnOnce(&mut Turns, &Signs) -> T) -> T {
        let (result, mut woken) = {
            let _lock = self.turns.lock();
            let result = change(&mut self.turns, &self.signs);
            (result, std::mem::take(&mut self.turns.woken))
        };
        while woken != 0 {
            self.signs.parkers[woken.trailing_zeros() as usize].wake();
            woken &= woken - 1;
        }
        result
    }

    /// Whether a task waits, a turn is free, and no thread is there to take them.
    #[inline(always)]
    pub fn has_open_turn(&self) -> bool {
        self.signs.open.load(Ordering::Relaxed) != 0 && self.signs.queued.load(Ordering::Relaxed) != 0
    }

    /// The number of a new helper, if one more is of use now. The caller starts it.
    pub fn needs_helper(&mut self) -> Option<u32> {
        let _lock = self.turns.lock();
        let turns = &mut *self.turns;
        let helpers = turns.helpers.len() as u32;
        let is_enough =
            !turns.idle.is_empty() || !turns.ready.is_empty() || self.signs.queued.load(Ordering::Relaxed) == 0;
        let most = turns.width + self.settings.spare;
        if helpers + 1 >= most || is_enough && helpers + 1 >= turns.width {
            return None;
        }
        turns.helpers.push(None);
        Some(helpers + 1)
    }

    /// Keeps a new helper for `end`.
    pub fn add_helper(&mut self, number: u32, thread: JoinHandle<()>) {
        let _lock = self.turns.lock();
        self.turns.helpers[number as usize - 1] = Some(thread);
    }

    /// Lets more threads run, for a set of many results.
    pub fn widen(&mut self) {
        let most = self.settings.most;
        self.arrange(|turns, signs| {
            turns.free += most - turns.width;
            turns.width = most;
            turns.use_free(signs);
        });
    }

    /// How many threads can run at the same time now.
    pub fn width(&self) -> u32 {
        self.turns.width
    }

    pub fn taken(&self) -> u64 {
        let _lock = self.queue.lock();
        self.queue.taken
    }

    /// Gives cells to the helpers.
    pub fn push(&mut self, task: Task) {
        let giver = Giver { thread: self.me, number: self.given };
        self.given += 1;
        self.queue_task(Task { giver, ..task }, VecDeque::push_back);
    }

    /// Gives the rest of a task back, which was the oldest one.
    pub fn give_back(&mut self, rest: Task) {
        self.queue_task(rest, VecDeque::push_front);
    }

    fn queue_task(&mut self, task: Task, add: fn(&mut VecDeque<Task>, Task)) {
        {
            let _lock = self.queue.lock();
            add(&mut self.queue.tasks, task);
            self.signs.queued.swap(self.queue.tasks.len() as u32, Ordering::SeqCst);
        }
        if self.signs.room.load(Ordering::SeqCst) == 0 {
            return;
        }
        let parts = (task.end - task.next).div_ceil(self.settings.batch);
        self.arrange(|turns, signs| {
            for _ in 0..parts.min(turns.free) {
                let Some(next) = turns.idle.pop() else { break };
                turns.start(next);
            }
            turns.show(signs);
        });
    }

    pub fn push_work(&mut self, work: Work) {
        {
            let _lock = self.queue.lock();
            self.queue.works.push_back(work);
        }
        self.push(Task::new(How::Work, 0, 0..1));
    }

    /// Does the oldest work that nobody has done.
    pub fn do_work(&mut self) {
        let next = |team: &mut Team| {
            let _lock = team.queue.lock();
            team.queue.works.pop_front()
        };
        while let Some(work) = next(self) {
            if work() {
                return;
            }
        }
    }

    /// Whether no thread has gone through this list or set to force all that is in it. A value can contain itself, and many
    /// values can share one, so without this the helpers have work without an end.
    pub fn is_new_walk(&mut self, value: Word) -> bool {
        let _lock = self.walked.lock();
        self.walked.insert(value)
    }

    /// Remembers a thunk whose error a `tryEval` catches. If the thunk fails again, Nix shows the traces of the first time, too.
    pub fn note_caught(&mut self, thunk: Word) {
        let _lock = self.caught.lock();
        self.caught.insert(thunk);
    }

    pub fn was_caught(&self, thunk: Word) -> bool {
        let _lock = self.caught.lock();
        self.caught.contains(&thunk)
    }

    /// The oldest task, or `None` if there is none or another thread uses the queue. The caller gives back what is too much for
    /// it.
    pub fn take(&mut self) -> Option<Task> {
        if self.signs.queued.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let _lock = self.queue.try_lock()?;
        let Queue { tasks, taken, givers, .. } = &mut *self.queue;
        let task = tasks.pop_front()?;
        *taken += 1;
        givers[self.me as usize] = Some(task.giver);
        self.signs.stops[self.me as usize].fetch_and(!stop::TASK, Ordering::Relaxed);
        self.signs.queued.store(tasks.len() as u32, Ordering::SeqCst);
        Some(task)
    }

    /// Sleeps until there is a task. A new helper has no turn yet. `None`: the helper has to end.
    pub fn sleep_idle(&mut self, area: Option<Area>) -> Option<Area> {
        let me = self.me;
        self.arrange(|turns, signs| {
            turns.idle.push(me);
            match area {
                Some(area) => turns.release(signs, area),
                None => turns.use_free(signs),
            }
        });
        self.sleep()
    }

    /// Waits until somebody gives this thread a turn.
    fn sleep(&mut self) -> Option<Area> {
        self.signs.parkers[self.me as usize].sleep();
        let _lock = self.turns.lock();
        self.turns.handed[self.me as usize].take()
    }

    /// Whether a thread waits for a turn.
    pub fn has_ready(&self) -> bool {
        self.signs.ready.load(Ordering::Relaxed) != 0
    }

    /// Lets a thread run that has waited for a turn.
    pub fn give_way(&mut self, area: Area) -> Option<Area> {
        let me = self.me;
        let kept = self.arrange(|turns, signs| {
            let Some(next) = turns.ready.pop_front() else { return Some(area) };
            turns.hand(next, area);
            turns.idle.push(me);
            turns.show(signs);
            None
        });
        kept.or_else(|| self.sleep())
    }

    /// Waits for the end of a thunk that another thread runs. `area` returns with the thread.
    pub fn wait(&mut self, thunk: Word, area: &mut Area) -> Waited {
        const SPINS: u32 = 200;
        for _ in 0..SPINS {
            if !is_busy(state_of(thunk)) {
                return Waited::Changed;
            }
            std::hint::spin_loop();
        }
        let me = self.me;
        let needs_no_sleep = self.arrange(|turns, signs| {
            if turns.is_cycle(me, thunk) {
                return Some(Waited::Cycle);
            }
            if !ask_owner(thunk) {
                return Some(Waited::Changed);
            }
            turns.waits[me as usize] = thunk;
            turns.release(signs, std::mem::take(area));
            None
        });
        needs_no_sleep.unwrap_or_else(|| {
            *area = self.sleep().expect("no helper waits when all of them end");
            Waited::Changed
        })
    }

    /// Wakes the threads that wait for this thunk, which is not busy now. The main thread gets a turn first.
    #[cold]
    #[inline(never)]
    pub fn wake_waiters(&mut self, thunk: Word, area: &mut Area) {
        let me = self.me;
        let is_replaced = self.arrange(|turns, signs| {
            turns.end_waits(|waited| waited == thunk);
            turns.use_free(signs);
            let needs_turn = turns.ready.front() == Some(&0);
            if needs_turn {
                turns.ready.pop_front();
                turns.hand(0, std::mem::take(area));
                turns.ready.push_front(me);
                turns.show(signs);
            }
            needs_turn
        });
        if is_replaced {
            *area = self.sleep().expect("no helper waits when all of them end");
        }
    }

    /// For a helper that finds no room in the middle of an operation, so that it cannot return. It sleeps until the end of the
    /// program. Its thunks stay busy, and the main thread takes those that it needs.
    #[cold]
    pub fn leave(&mut self) -> ! {
        let me = self.me;
        self.arrange(|turns, signs| {
            turns.lost |= 1 << me;
            // Those that wait for this thread look at its thunk again.
            turns.end_waits(|_| true);
            turns.release(signs, Area::default());
        });
        let forever = Parker::new();
        loop {
            forever.sleep();
        }
    }

    pub fn has_lost(&self) -> bool {
        self.turns.lost != 0
    }

    /// See `par::wait_idle`.
    pub(super) fn wait_idle(&mut self) {
        self.signs.stops.iter().for_each(|stops| _ = stops.fetch_or(stop::ALL, Ordering::SeqCst));
        let mut tries = 0;
        while !self.is_idle() {
            tries += 1;
            if tries < 100 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
        }
        self.signs.stops.iter().for_each(|stops| _ = stops.fetch_and(!stop::ALL, Ordering::SeqCst));
        // The memory of these values can have others after this.
        let _lock = self.walked.lock();
        self.walked.clear();
    }

    pub(crate) fn is_idle(&mut self) -> bool {
        {
            let _lock = self.queue.lock();
            self.queue.tasks.clear();
            self.queue.works.clear();
            self.signs.queued.store(0, Ordering::SeqCst);
        }
        let _lock = self.turns.lock();
        let turns = &*self.turns;
        turns.free == turns.width - 1 && turns.ready.is_empty() && turns.waits.iter().all(|&thunk| thunk == 0)
    }

    /// Ends all helpers. After this, there is one thread.
    pub fn end(&mut self) {
        self.wait_idle();
        let helpers = {
            let _lock = self.turns.lock();
            std::mem::take(&mut self.turns.helpers)
        };
        for number in 1..=helpers.len() {
            self.signs.parkers[number].wake();
        }
        for (i, helper) in helpers.into_iter().enumerate() {
            if !self.turns.is_lost(i as u32 + 1)
                && let Some(helper) = helper
            {
                let _ = helper.join();
            }
        }
        super::set_on(false);
    }
}

impl Drop for Team {
    fn drop(&mut self) {
        if self.me == 0 {
            self.end();
        }
    }
}

fn state_of(thunk: Word) -> u32 {
    unsafe { super::read(at(thunk)) }
}

/// Makes sure that the owner of a thunk calls `wake_waiters` at its end. False if it is not busy now.
fn ask_owner(thunk: Word) -> bool {
    // SAFETY: the address of a thunk.
    let place = unsafe { &*(at(thunk) as *const AtomicU32) };
    loop {
        let state = place.load(Ordering::SeqCst);
        if !is_busy(state) {
            return false;
        }
        let asked = state | WAITED;
        assert!(asked != state::FAILED, "body 0 is no body of a thunk");
        if asked == state || place.compare_exchange(state, asked, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{many, vm_with};
    use crate::vm::Options;

    #[test]
    fn threads_for_a_computer() {
        let counts = |processors| {
            let settings = Settings::for_processors(processors);
            (settings.width, settings.most)
        };
        assert_eq!([0, 1, 2, 4, 6, 64].map(counts), [(1, 1), (1, 1), (2, 2), (4, 4), (6, 6), (8, 8)]);
        for count in [1, 8, 1000] {
            let settings = Settings::with_threads(count);
            assert!(settings.width + settings.spare <= MAX_THREADS as u32);
        }
    }

    #[test]
    fn helpers_take_the_oldest_task() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let team = &mut vm.par.team;
        for (source, end) in [(1, 7), (2, 1)] {
            team.push(Task::new(How::Value, source, 0..end));
        }
        let first = team.take().expect("a task");
        team.give_back(Task { next: 3, ..first });
        let tasks: Vec<_> = std::iter::from_fn(|| team.take()).map(|task| (task.source, task.next, task.end)).collect();
        assert_eq!(tasks, [(1, 3, 7), (2, 0, 1)]);
        assert_eq!(team.taken(), 3);
        assert!(team.is_idle());
    }

    #[test]
    fn a_thunk_of_a_waiting_or_lost_thread_is_a_cycle() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let owned = |vm: &mut crate::vm::Vm, owner: u32| {
            let thunk = vm.heap.thunk(1, 0);
            unsafe { *at(thunk) = 1 << 2 | state::BUSY | owner << super::super::OWNER_SHIFT };
            thunk
        };
        let (first, second, third) = (owned(&mut vm, 1), owned(&mut vm, 2), owned(&mut vm, 3));
        let turns = &mut *vm.par.team.turns;
        assert!(!turns.is_cycle(0, first));
        turns.waits[1] = second;
        assert!(!turns.is_cycle(0, first) && turns.is_cycle(2, first));
        turns.lost = 1 << 3;
        turns.waits[2] = third;
        assert!(turns.is_cycle(0, first) && turns.is_cycle(0, third));
        (turns.waits[1], turns.waits[2]) = (0, 0);
    }
}
