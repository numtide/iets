//! Which threads run, and the cells that wait for a helper.
//!
//! There are more threads than may run at the same time, because some of them wait for a thunk of another one. A thread that
//! may run has a turn, and with it a part of the heap. A thread that waits or has no task gives both away.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use native::park::Parker;

use super::{MAX_THREADS, Shared, WAITED, is_busy, owner_of};
use crate::heap::{Area, at, state};
use crate::sys::Part;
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
    /// 8 threads make one NixOS system 5 % faster than 4 do, but they need a third more cycles. For a set of all packages
    /// they save a third of the time.
    pub fn for_processors(count: usize) -> Settings {
        let threads = |most: usize| count.clamp(1, most) as u32;
        Settings { width: threads(4), most: threads(8), ..Settings::with_threads(1) }
    }

    pub fn with_threads(count: u32) -> Settings {
        let count = count.clamp(1, MAX_THREADS as u32 - 8);
        Settings { width: count, most: count, spare: 24.min(MAX_THREADS as u32 - count), batch: 4, start: 100 }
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
    /// How often a helper had to stop in the middle of the first cell.
    pub stops: u32,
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
    helpers: Vec<JoinHandle<()>>,
    /// A bit for each helper that has left. See `Team::leave`.
    lost: u64,
}

/// The cells that wait for a helper.
#[derive(Default)]
struct Queue {
    tasks: VecDeque<Task>,
    /// How many parts of tasks the helpers have taken.
    taken: u64,
    /// The helpers may not work now, so `Signs::queued` is 0.
    is_closed: bool,
}

impl Queue {
    fn show(&self, signs: &Signs) {
        signs.queued.swap(if self.is_closed { 0 } else { self.tasks.len() as u32 }, Ordering::SeqCst);
    }
}

/// What a thread reads without a lock.
struct Signs {
    parkers: [Parker; MAX_THREADS],
    /// The number of tasks that a helper can take.
    queued: AtomicU32,
    /// `Turns::free`, or 0 if no helper is idle.
    room: AtomicU32,
    /// The number of threads in `Turns::ready`.
    ready: AtomicU32,
    /// All helpers end their tasks.
    stop: AtomicU32,
    /// How often there was a pause.
    pauses: AtomicU32,
    /// See `Team::set_room`.
    heap: AtomicUsize,
}

/// The handle of one thread. Thread 0 frees the rest.
pub struct Team {
    me: u32,
    pub settings: Settings,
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
    fn hand(&mut self, signs: &Signs, thread: u32, area: Area) {
        self.handed[thread as usize] = Some(area);
        signs.parkers[thread as usize].wake();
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
            self.start(signs, next);
        }
        self.show(signs);
    }

    fn start(&mut self, signs: &Signs, thread: u32) {
        self.free -= 1;
        let area = self.areas.pop().unwrap_or_default();
        self.hand(signs, thread, area);
    }

    fn show(&self, signs: &Signs) {
        signs.room.store(if self.idle.is_empty() { 0 } else { self.free }, Ordering::SeqCst);
        signs.ready.store(self.ready.len() as u32, Ordering::SeqCst);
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
        };
        let signs = Signs {
            parkers: [const { Parker::new() }; MAX_THREADS],
            queued: AtomicU32::new(0),
            room: AtomicU32::new(0),
            ready: AtomicU32::new(0),
            stop: AtomicU32::new(0),
            pauses: AtomicU32::new(0),
            heap: AtomicUsize::new(usize::MAX),
        };
        super::set_on(settings.most > 1);
        Team {
            me: 0,
            settings,
            turns: Shared::new(turns),
            queue: Shared::new(Queue::default()),
            walked: Shared::new(HashSet::new()),
            caught: Shared::new(HashSet::new()),
            signs: Shared::new(signs),
        }
    }

    pub fn again(&self, helper: u32) -> Team {
        Team {
            me: helper,
            settings: self.settings,
            turns: self.turns.again(helper),
            queue: self.queue.again(helper),
            walked: self.walked.again(helper),
            caught: self.caught.again(helper),
            signs: self.signs.again(helper),
        }
    }

    /// Whether the helpers have to end their tasks.
    #[inline(always)]
    pub fn must_stop(&self) -> bool {
        self.signs.stop.load(Ordering::Relaxed) != 0
    }

    /// The number of a new helper, if one more is of use now.
    pub fn needs_helper(&self) -> Option<u32> {
        let _lock = self.turns.lock();
        let turns = &*self.turns;
        let helpers = turns.helpers.len() as u32;
        let is_enough =
            !turns.idle.is_empty() || !turns.ready.is_empty() || self.signs.queued.load(Ordering::Relaxed) == 0;
        let most = turns.width + self.settings.spare;
        (helpers + 1 < turns.width || !is_enough && helpers + 1 < most).then_some(helpers + 1)
    }

    /// Keeps a new helper for `end`.
    pub fn add_helper(&mut self, thread: JoinHandle<()>) {
        let _lock = self.turns.lock();
        self.turns.helpers.push(thread);
    }

    /// Lets more threads run, for a set of many results.
    pub fn widen(&mut self) {
        let _lock = self.turns.lock();
        let turns = &mut *self.turns;
        let more = self.settings.most - turns.width;
        turns.width += more;
        turns.free += more;
        turns.use_free(&self.signs);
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
        {
            let _lock = self.queue.lock();
            self.queue.tasks.push_back(task);
            self.queue.show(&self.signs);
            if self.queue.is_closed {
                return;
            }
        }
        if self.signs.room.load(Ordering::SeqCst) == 0 {
            return;
        }
        let _lock = self.turns.lock();
        let turns = &mut *self.turns;
        for _ in 0..(task.end - task.next).div_ceil(self.settings.batch) {
            if turns.free == 0 {
                break;
            }
            let Some(next) = turns.idle.pop() else { break };
            turns.start(&self.signs, next);
        }
        turns.show(&self.signs);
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

    /// During a pause. `renew` gives the new word of what is live. Nobody needs a task for a dead value.
    pub fn move_words(&mut self, renew: impl Fn(Word) -> Option<Word>) {
        let caught = std::mem::take(&mut *self.caught);
        *self.caught = caught.into_iter().filter_map(&renew).collect();
        self.queue.tasks.retain_mut(|task| renew(task.source).map(|source| task.source = source).is_some());
    }

    pub fn was_caught(&self, thunk: Word) -> bool {
        let _lock = self.caught.lock();
        self.caught.contains(&thunk)
    }

    /// Some cells of the oldest task.
    pub fn take(&mut self) -> Option<Task> {
        if self.signs.queued.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let _lock = self.queue.lock();
        let queue = &mut *self.queue;
        if queue.is_closed {
            return None;
        }
        let task = queue.tasks.front_mut()?;
        queue.taken += 1;
        let mut part = *task;
        part.end = part.end.min(part.next + self.settings.batch);
        (task.next, task.stops) = (part.end, 0);
        if task.next == task.end {
            queue.tasks.pop_front();
            queue.show(&self.signs);
        }
        Some(part)
    }

    /// Whether a helper has to end its task now, but this or another one can go on with it later.
    pub fn is_pausing(&self) -> bool {
        self.must_stop() || !self.has_room()
    }

    /// Keeps the rest of a task while `is_pausing`.
    pub fn put_back(&mut self, rest: Task) {
        let _lock = self.queue.lock();
        self.queue.tasks.push_front(rest);
        self.queue.is_closed = self.is_pausing();
        self.queue.show(&self.signs);
    }

    /// Lets the helpers work if they may.
    fn open(&mut self) {
        {
            let _lock = self.queue.lock();
            self.queue.is_closed = self.is_pausing();
            self.queue.show(&self.signs);
            if self.queue.is_closed {
                return;
            }
        }
        let _lock = self.turns.lock();
        self.turns.use_free(&self.signs);
    }

    /// Sleeps until there is a task. A new helper has no turn yet. `None`: the helper has to end.
    pub fn sleep_idle(&mut self, area: Option<Area>) -> Option<Area> {
        {
            let _lock = self.turns.lock();
            let turns = &mut *self.turns;
            turns.idle.push(self.me);
            match area {
                Some(area) => turns.release(&self.signs, area),
                None => turns.use_free(&self.signs),
            }
        }
        self.sleep()
    }

    /// Waits until somebody gives this thread a turn.
    fn sleep(&mut self) -> Option<Area> {
        self.signs.parkers[self.me as usize].sleep();
        let _lock = self.turns.lock();
        self.turns.handed[self.me as usize].take()
    }

    /// Lets a thread run that has waited for a turn.
    pub fn give_way(&mut self, area: Area) -> Option<Area> {
        if self.signs.ready.load(Ordering::Relaxed) == 0 {
            return Some(area);
        }
        {
            let _lock = self.turns.lock();
            let turns = &mut *self.turns;
            let Some(next) = turns.ready.pop_front() else { return Some(area) };
            turns.hand(&self.signs, next, area);
            turns.idle.push(self.me);
            turns.show(&self.signs);
        }
        self.sleep()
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
        {
            let _lock = self.turns.lock();
            let turns = &mut *self.turns;
            if turns.is_cycle(self.me, thunk) {
                return Waited::Cycle;
            }
            if !ask_owner(thunk) {
                return Waited::Changed;
            }
            turns.waits[self.me as usize] = thunk;
            turns.release(&self.signs, std::mem::take(area));
        }
        *area = self.sleep().expect("no helper waits when all of them end");
        Waited::Changed
    }

    /// Wakes the threads that wait for this thunk, which is not busy now. The main thread gets a turn first.
    #[cold]
    #[inline(never)]
    pub fn wake_waiters(&mut self, thunk: Word, area: &mut Area) {
        {
            let _lock = self.turns.lock();
            let turns = &mut *self.turns;
            // `helpers` does not have a new thread at once.
            for thread in 0..MAX_THREADS {
                if turns.waits[thread] == thunk {
                    turns.waits[thread] = 0;
                    if thread == 0 { turns.ready.push_front(0) } else { turns.ready.push_back(thread as u32) }
                }
            }
            turns.use_free(&self.signs);
            if turns.ready.front() != Some(&0) {
                return;
            }
            turns.ready.pop_front();
            turns.hand(&self.signs, 0, std::mem::take(area));
            turns.ready.push_front(self.me);
            turns.show(&self.signs);
        }
        *area = self.sleep().expect("no helper waits when all of them end");
    }

    /// For a helper that finds no room in the middle of an operation, so that it cannot return. It sleeps until the end of the
    /// program. Its thunks stay busy, and the main thread takes those that it needs.
    #[cold]
    pub fn leave(&mut self) -> ! {
        {
            let _lock = self.turns.lock();
            let turns = &mut *self.turns;
            turns.lost |= 1 << self.me;
            // Those that wait for this thread look at its thunk again.
            for thread in 0..MAX_THREADS {
                if std::mem::take(&mut turns.waits[thread]) != 0 {
                    if thread == 0 { turns.ready.push_front(0) } else { turns.ready.push_back(thread as u32) }
                }
            }
            turns.release(&self.signs, Area::default());
        }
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
        self.stop_all();
        {
            let _lock = self.queue.lock();
            self.queue.tasks.clear();
        }
        self.go_on();
    }

    fn go_on(&mut self) {
        self.signs.stop.store(0, Ordering::SeqCst);
        self.open();
    }

    /// Until `go_on`, no helper works.
    fn stop_all(&mut self) {
        self.signs.stop.store(1, Ordering::SeqCst);
        {
            let _lock = self.queue.lock();
            self.queue.is_closed = true;
            self.queue.show(&self.signs);
        }
        let mut tries = 0;
        while !self.is_idle() {
            self.wake_all();
            tries += 1;
            if tries < 100 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
        }
        // The memory of these values can have others after this, and nobody has ended these walks.
        let _lock = self.walked.lock();
        self.walked.clear();
    }

    /// The main thread wants all helpers to end, but some can wait for a thunk of it.
    fn wake_all(&mut self) {
        let _lock = self.turns.lock();
        let turns = &mut *self.turns;
        for thread in 1..MAX_THREADS {
            let thunk = std::mem::take(&mut turns.waits[thread]);
            if thunk != 0 {
                forget_question(thunk);
                turns.ready.push_back(thread as u32);
            }
        }
        turns.use_free(&self.signs);
    }

    /// Only the main thread goes on. It can be in the middle of an evaluation, and has no lock. The result is the parts of the
    /// heap that nobody has now, or `None` if a helper has left and kept its part.
    pub fn pause(&mut self) -> Option<Vec<Area>> {
        self.stop_all();
        if self.has_lost() {
            self.go_on();
            return None;
        }
        Some(self.areas())
    }

    /// The helpers end their tasks if the parts of the heap have more than so many bytes.
    pub fn set_room(&mut self, bytes: usize) {
        self.signs.heap.store(bytes, Ordering::Relaxed);
        self.open();
    }

    pub fn has_room(&self) -> bool {
        Part::Objects.taken() + Part::Thunks.taken() <= self.signs.heap.load(Ordering::Relaxed)
    }

    /// The end of a pause. Each helper forgets what it remembers of the heap: see `is_other_pause`.
    pub fn resume(&mut self) {
        self.signs.pauses.fetch_add(1, Ordering::Release);
        self.go_on();
    }

    /// Whether there was a pause since a helper called this with the same place.
    pub fn is_other_pause(&self, last: &mut u32) -> bool {
        let now = self.signs.pauses.load(Ordering::Acquire);
        std::mem::replace(last, now) != now
    }

    /// The parts of the heap that no thread has.
    pub fn areas(&mut self) -> Vec<Area> {
        let _lock = self.turns.lock();
        std::mem::take(&mut self.turns.areas)
    }

    pub(crate) fn is_idle(&self) -> bool {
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
            if !self.turns.is_lost(i as u32 + 1) {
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

/// The contrary of `ask_owner`, if nobody waits for the thunk any more.
fn forget_question(thunk: Word) {
    // SAFETY: the address of a thunk.
    let place = unsafe { &*(at(thunk) as *const AtomicU32) };
    let without = |state: u32| is_busy(state).then_some(state & !WAITED);
    let _ = place.try_update(Ordering::SeqCst, Ordering::SeqCst, without);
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
        assert_eq!([0, 1, 2, 4, 6, 64].map(counts), [(1, 1), (1, 1), (2, 2), (4, 4), (4, 6), (4, 8)]);
        for count in [1, 8, 1000] {
            let settings = Settings::with_threads(count);
            assert!(settings.width + settings.spare <= MAX_THREADS as u32);
        }
    }

    #[test]
    fn helpers_take_parts_of_the_oldest_task() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let team = &mut vm.par.team;
        team.settings.batch = 3;
        for (source, end) in [(1, 7), (2, 1)] {
            team.push(Task { how: How::Value, source, next: 0, end, calls: 0, stops: 0 });
        }
        let parts: Vec<_> = std::iter::from_fn(|| team.take()).map(|task| (task.source, task.next, task.end)).collect();
        assert_eq!(parts, [(1, 0, 3), (1, 3, 6), (1, 6, 7), (2, 0, 1)]);
        assert_eq!(team.taken(), 4);
        assert!(team.is_idle());
    }

    #[test]
    fn a_pause_keeps_the_tasks_for_live_values() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let team = &mut vm.par.team;
        for source in [1, 2] {
            team.push(Task { how: How::Value, source, next: 0, end: 1, calls: 0, stops: 0 });
        }
        team.set_room(0);
        assert!(team.take().is_none());
        team.set_room(usize::MAX);
        let first = team.take().expect("a task");
        assert!(team.pause().is_some());
        team.put_back(Task { stops: 1, ..first });
        assert!(team.take().is_none());
        team.move_words(|source| (source == 1).then_some(3));
        team.resume();
        let left: Vec<_> = std::iter::from_fn(|| team.take()).map(|task| (task.source, task.stops)).collect();
        assert_eq!(left, [(3, 1)]);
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
