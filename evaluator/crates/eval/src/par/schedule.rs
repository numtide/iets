//! Which threads run, and the cells that wait for a helper.
//!
//! There are more threads than may run at the same time, because some of them wait for a thunk of another one. A thread that
//! may run has a turn, and with it a part of the heap. A thread that waits or has no task gives both away.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use native::host::Seat;
use native::park::Parker;

use super::results::{Bytes, Limits, Results};
use super::{MAX_THREADS, Shared, WAITED, is_busy, owner_of};
use crate::ahead::{self, pace};
use crate::heap::{Area, at, state};
use crate::vm::Vm;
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

/// Of more tasks than this, most are done or given up before a helper comes to them. And each end of a `tryEval` looks at all.
const MOST_TASKS: u32 = 1 << 10;

/// The main thread waits so long for a helper that is in a function of the host.
pub(super) const MOST_AWAY: Duration = Duration::from_millis(20);
/// The same at the end: after that, the host frees what these functions use.
const MOST_AWAY_AT_END: Duration = Duration::from_secs(2);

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

impl Giver {
    pub fn is_main(self) -> bool {
        self.thread == 0
    }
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
    /// How often a helper had to stop in the middle of the first cell.
    pub stops: u32,
    /// The main thread sleeps until nobody has a part of this task: see `Team::ask`.
    pub is_asked: bool,
    /// A collection keeps the source, because nobody else has it.
    pub is_kept: bool,
    /// The cells are results of the whole evaluation: see `results.rs`.
    pub is_result: bool,
    /// The task is for a later result than that of the main thread.
    pub is_far: bool,
    /// The evaluation of this cell of the main thread gave the task away: see `ahead::start_root`. 0: the main thread itself.
    pub root: u32,
    /// A larger one comes first: `Giver::number` of the task for the root, and then the place of the root in it. The main thread needs
    /// the cells that it gave away last first, because they belong to what it evaluates now. And the helpers end one cell before
    /// they start the next one, because a half of a large one needs much memory.
    pub order: u64,
}

impl Task {
    /// The order if this cell is the first one.
    pub fn order_at(&self, cell: u32) -> u64 {
        match self.how {
            // It is short, and others would come before it for ever.
            How::Work => u64::MAX,
            _ if self.giver.is_main() => (self.giver.number as u64) << 32 | (u32::MAX - cell) as u64,
            _ => self.order,
        }
    }

    pub fn new(how: How, source: Word, cells: Range<u32>) -> Task {
        Task {
            how,
            source,
            next: cells.start,
            end: cells.end,
            calls: 0,
            giver: Giver::default(),
            stops: 0,
            is_asked: false,
            is_kept: false,
            is_result: false,
            is_far: false,
            root: 0,
            order: 0,
        }
    }
}

pub enum Waited {
    /// The state of the thunk is another one now.
    Changed,
    /// The owner waits for this thread, or it has left.
    Cycle,
}

/// What the main thread knows of a helper.
pub struct Helper {
    pub(crate) thread: JoinHandle<()>,
    pub(crate) seat: Arc<Seat>,
    pub(crate) vm: *mut Vm,
}

// SAFETY: only the main thread uses `vm`, and only while its thread is away for ever.
unsafe impl Send for Helper {}

/// Who runs. It is behind its lock.
struct Turns {
    /// The threads of the collector read it without the lock.
    width: AtomicU32,
    /// How many more threads may run. It is less than zero after the main thread has come back from `Team::ask`.
    free: i32,
    /// The thunk that a thread waits for, or 0.
    waits: [Word; MAX_THREADS],
    /// Threads that can go on, but too many others run.
    ready: VecDeque<u32>,
    /// Helpers without a task.
    idle: Vec<u32>,
    /// The helpers from this number on exist only for `Team::ask`. All others can rest, each with a part of a large task.
    usual: u32,
    /// The heap parts of the turns that are free.
    areas: Vec<Area>,
    /// The heap part of a thread that somebody has woken.
    handed: [Option<Area>; MAX_THREADS],
    /// `None`: a thread starts this helper now, or the system refused it.
    helpers: Vec<Option<Helper>>,
    /// A bit for each helper that never goes on. See `Team::leave` and `Team::take_from_those_away`.
    lost: u64,
    /// Those of them whose part of the heap and whose thunks nobody has.
    left: u64,
    /// Those whose thunks the main thread has to take. See `Vm::take_thunks`.
    gone: u64,
    /// A bit for each thread with a new turn that still sleeps. See `Team::arrange`.
    woken: u64,
    /// A bit for each helper that rests. See `Team::rest`.
    resting: u64,
    /// The main thread waits in `Team::ask`, and how many turns it gave for that.
    lent: i32,
}

/// The cells that wait for a helper.
struct Queue {
    tasks: VecDeque<Task>,
    results: Results,
    works: VecDeque<Work>,
    /// How many parts of tasks the helpers have taken.
    taken: u64,
    /// Who gave the last task of each helper.
    givers: [Option<Giver>; MAX_THREADS],
    /// The helpers may not work now, so `Signs::queued` is 0.
    is_closed: bool,
    asked: Asked,
}

/// What became of the task of `Team::ask`.
#[derive(Clone, Copy, Default, Debug)]
pub struct Asked {
    /// The helpers that have a cell of it.
    pub running: u32,
    /// The cells that nobody has taken.
    pub waiting: u32,
    /// The cells without a value after a helper had them, and those of them with an error that `tryEval` catches.
    pub open: u32,
    pub thrown: u32,
    /// Nix perhaps does not come to the cells that are left: one has failed, or says that nobody needs the others.
    pub is_decided: bool,
}

/// How the helpers go on that have a cell of `Team::ask`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Progress {
    /// None of them waits for a turn.
    pub has_turns: bool,
    /// None of them makes a guess. So each one ends if Nix does.
    pub is_sure: bool,
}

impl Queue {
    fn new() -> Queue {
        Queue {
            tasks: VecDeque::new(),
            results: Results::new(),
            works: VecDeque::new(),
            taken: 0,
            givers: [None; MAX_THREADS],
            is_closed: false,
            asked: Asked::default(),
        }
    }

    /// Only a task of `Team::ask` comes before this one.
    fn add_first(&mut self, mut task: Task) {
        if task.is_result {
            return self.results.give_back(task);
        }
        task.order = task.order_at(task.next);
        let place = self.tasks.partition_point(|other| other.is_asked || other.order > task.order);
        self.tasks.insert(place, task);
    }

    /// Behind those that the main thread needs at the same time or before.
    fn add(&mut self, mut task: Task) {
        task.order = task.order_at(task.next);
        let place = self.tasks.partition_point(|other| other.is_asked || other.order >= task.order);
        self.tasks.insert(place, task);
        if self.tasks.len() > MOST_TASKS as usize
            && let Some(last) = self.tasks.iter().rposition(|last| last.how != How::Work && !last.is_kept)
        {
            self.tasks.remove(last);
        }
    }

    /// Whether a cell of `Team::ask` waits. A helper can have it also if the queue is closed for all others.
    fn has_asked(&self) -> bool {
        self.tasks.front().is_some_and(|task| task.is_asked)
    }

    fn show(&self, signs: &Signs) {
        let is_asking = self.has_asked() && (!self.is_closed || signs.has_room_for_asked());
        signs.is_asking.store(is_asking, Ordering::SeqCst);
        let mut count = self.tasks.len() as u32;
        if self.results.is_open() {
            let now = Bytes::now();
            count += self.results.may_start(now) as u32;
            self.results.show(&signs.results, now);
        }
        signs.queued.swap(if self.is_closed { is_asking as u32 } else { count }, Ordering::SeqCst);
    }
}

/// Why a helper ends its task, in `Signs::stops`.
mod stop {
    /// Nobody needs the values, or they need too much memory.
    pub const TASK: u32 = 1;
    /// All helpers end their tasks. Perhaps they go on with them later.
    pub const ALL: u32 = 2;
    /// This helper ends its task, and somebody goes on with it later.
    pub const LATER: u32 = 4;
    /// This helper itself has ended what it does with a cell. See `ahead::give_up`.
    pub const CELL: u32 = 8;
    /// No reason to stop: `ahead::pace` measures, and the questions pay for that only then.
    pub const PACE: u32 = 16;
}

/// After so many tasks that were too deep, the main thread goes on alone. In a chain of values that is nearly too deep for Nix,
/// each task would start one level lower and lose all that it does. The main thread would wait for each of them.
const MOST_TOO_DEEP: u32 = 8;

/// What a thread reads without a lock.
struct Signs {
    parkers: [Parker; MAX_THREADS],
    /// The number of tasks that a helper can take.
    queued: AtomicU32,
    /// `Turns::free`, or 0 if no usual helper is idle.
    room: AtomicU32,
    /// `Turns::free`, or 0 if a thread is there that can take a turn.
    open: AtomicU32,
    /// The number of threads in `Turns::ready`.
    ready: AtomicU32,
    /// For each thread, bits of `stop`.
    stops: [AtomicU32; MAX_THREADS],
    /// How often there was a pause.
    pauses: AtomicU32,
    /// How many tasks ended because of `max-call-depth`.
    too_deep: AtomicU32,
    /// More threads run than may.
    is_over: AtomicBool,
    /// A bit for each helper that the main thread may not wait for without an end. See `Team::start_guess`.
    guesses: AtomicU64,
    /// The main thread sleeps in `Team::ask`, and nobody has taken some of the cells.
    is_asking: AtomicBool,
    /// A bit for each helper with a cell of `Team::ask`.
    asked: AtomicU64,
    /// See `Team::set_room`, and the same for the helpers with a cell of `Team::ask`.
    heap: AtomicUsize,
    heap_for_asked: AtomicUsize,
    results: Limits,
}

impl Signs {
    fn has_room_for_asked(&self) -> bool {
        ahead::heap_bytes() <= self.heap_for_asked.load(Ordering::Relaxed)
    }
}

/// The handle of one thread. Thread 0 frees the rest.
pub struct Team {
    me: u32,
    /// After this, another team can have switched the threads on.
    has_ended: bool,
    pub settings: Settings,
    /// How many tasks this thread has given away.
    given: u32,
    turns: Shared<Turns>,
    queue: Shared<Queue>,
    /// See `is_new_walk`.
    walked: Shared<HashSet<Word>>,
    /// See `note_caught`.
    caught: Shared<HashMap<Word, Option<u64>>>,
    signs: Shared<Signs>,
    started: Instant,
    /// How long the main thread has waited for guesses that did not end.
    waited: Duration,
}

/// The main thread waits no longer for one guess.
const MOST_PATIENCE: Duration = Duration::from_millis(100);

impl Turns {
    /// Lets a thread run that sleeps, with the turn of the caller.
    fn hand(&mut self, thread: u32, area: Area) {
        self.handed[thread as usize] = Some(area);
        self.woken |= 1 << thread;
    }

    /// The caller gives its turn away. A thread that the main thread waits for gets it, also if more threads run than may: the
    /// others perhaps never end.
    fn release(&mut self, signs: &Signs, area: Area) {
        if let Some(next) = self.take_needed() {
            self.hand(next, area);
            return self.show(signs);
        }
        self.free += 1;
        self.areas.push(area);
        self.use_free(signs);
    }

    /// Lets threads run as long as there are turns and work.
    fn use_free(&mut self, signs: &Signs) {
        // A thread that adds a task looks at `room` after that. So one of both sees what the other one did.
        self.show(signs);
        while self.free > 0 {
            let asked = signs.is_asking.load(Ordering::SeqCst).then(|| self.idle.pop()).flatten();
            let next = match asked.or_else(|| self.take_ready(signs)) {
                None if signs.queued.load(Ordering::SeqCst) != 0 => self.take_idle(),
                next => next,
            };
            let Some(next) = next else { break };
            self.start(next);
        }
        self.show(signs);
    }

    /// Takes the thread out of `ready` that has to run before the main thread can go on.
    fn take_needed(&mut self) -> Option<u32> {
        let last = self.owners(self.waits[0]).last()?;
        let place = self.ready.iter().position(|&thread| thread == last)?;
        self.ready.remove(place)
    }

    /// Takes the next thread out of `ready`. Those that the main thread waits for come first.
    fn take_ready(&mut self, signs: &Signs) -> Option<u32> {
        let asked = signs.asked.load(Ordering::SeqCst);
        let is_first = |&thread: &u32| {
            let waits_for_it = |other: u32| self.owners(self.waits[other as usize]).any(|owner| owner == thread);
            thread == 0 || waits_for_it(0) || threads_in(asked).any(|other| other == thread || waits_for_it(other))
        };
        let place = if self.ready.len() < 2 { 0 } else { self.ready.iter().position(is_first).unwrap_or(0) };
        self.ready.remove(place)
    }

    /// A helper for a usual task.
    fn take_idle(&mut self) -> Option<u32> {
        let place = self.idle.iter().rposition(|&thread| thread < self.usual)?;
        Some(self.idle.swap_remove(place))
    }

    fn start(&mut self, thread: u32) {
        self.free -= 1;
        let area = self.areas.pop().unwrap_or_default();
        self.hand(thread, area);
    }

    fn show(&self, signs: &Signs) {
        let (has_idle, has_ready) = (!self.idle.is_empty(), !self.ready.is_empty());
        let free = self.free.max(0) as u32;
        let has_room = self.idle.iter().any(|&thread| thread < self.usual);
        signs.room.store(if has_room { free } else { 0 }, Ordering::SeqCst);
        signs.open.store(if has_idle || has_ready { 0 } else { free }, Ordering::SeqCst);
        signs.is_over.store(self.free < 0, Ordering::SeqCst);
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

    /// Whether the owner of a thunk waits for `me`, directly or not, or cannot go on.
    fn is_cycle(&self, me: u32, thunk: Word) -> bool {
        self.owners(thunk).any(|owner| owner == me || self.is_lost(owner) || owner == 0 && self.lent > 0)
    }

    /// The thread that has a thunk, then the one that this thread waits for, and so on.
    fn owners(&self, thunk: Word) -> impl Iterator<Item = u32> {
        let mut thunk = thunk;
        (0..MAX_THREADS).map_while(move |_| {
            let state = state_of((thunk != 0).then_some(thunk)?);
            is_busy(state).then(|| {
                thunk = self.waits[owner_of(state) as usize];
                owner_of(state)
            })
        })
    }

    /// Whether the owner of a thunk makes a guess, or waits for somebody who does.
    fn has_guess(&self, thunk: Word, signs: &Signs) -> bool {
        let guesses = signs.guesses.load(Ordering::SeqCst);
        guesses != 0 && self.owners(thunk).any(|owner| guesses >> owner & 1 == 1)
    }

    /// Whether the main thread waits for this one: for a cell of `ask`, or for a thunk that it surely needs. Then this one needs no
    /// share of the memory: with cells of `ask` that rest, there is no answer. Their limit is `Signs::heap_for_asked`.
    fn serves_main(&self, me: u32, signs: &Signs) -> bool {
        let guesses = signs.guesses.load(Ordering::SeqCst);
        let is_sure = |owner: &u32| guesses >> owner & 1 == 0;
        let waits_for_me = |thread: u32| self.owners(self.waits[thread as usize]).any(|owner| owner == me);
        self.owners(self.waits[0]).take_while(is_sure).any(|owner| owner == me)
            || threads_in(signs.asked.load(Ordering::SeqCst)).any(|thread| thread == me || waits_for_me(thread))
    }

    /// Those who wait for a thunk of the main thread end their tasks, because it sleeps in `Team::ask`.
    fn end_stuck(&mut self, signs: &Signs) {
        let is_stuck = |&thread: &usize| self.owners(self.waits[thread]).any(|owner| owner == 0);
        for thread in (1..MAX_THREADS).filter(is_stuck).collect::<Vec<_>>() {
            signs.stops[thread].fetch_or(stop::LATER, Ordering::SeqCst);
            forget_question(std::mem::take(&mut self.waits[thread]));
            self.ready.push_back(thread as u32);
        }
    }

    /// A thread that rests looks again whether it may go on.
    fn end_rests(&mut self) {
        self.ready.extend(threads_in(std::mem::take(&mut self.resting)));
    }
}

impl Team {
    pub fn new(settings: Settings) -> Team {
        let turns = Turns {
            width: AtomicU32::new(settings.width),
            free: settings.width as i32 - 1,
            waits: [0; MAX_THREADS],
            ready: VecDeque::new(),
            idle: Vec::new(),
            usual: settings.most + settings.spare,
            areas: Vec::new(),
            handed: [const { None }; MAX_THREADS],
            helpers: Vec::new(),
            lost: 0,
            left: 0,
            gone: 0,
            woken: 0,
            resting: 0,
            lent: 0,
        };
        let signs = Signs {
            parkers: [const { Parker::new() }; MAX_THREADS],
            queued: AtomicU32::new(0),
            room: AtomicU32::new(0),
            open: AtomicU32::new(0),
            ready: AtomicU32::new(0),
            stops: [const { AtomicU32::new(0) }; MAX_THREADS],
            pauses: AtomicU32::new(0),
            too_deep: AtomicU32::new(0),
            is_over: AtomicBool::new(false),
            guesses: AtomicU64::new(0),
            is_asking: AtomicBool::new(false),
            asked: AtomicU64::new(0),
            heap: AtomicUsize::new(usize::MAX),
            heap_for_asked: AtomicUsize::new(0),
            results: Limits::new(),
        };
        super::set_on(settings.most > 1);
        Team {
            me: 0,
            has_ended: false,
            settings,
            given: 0,
            turns: Shared::new(turns),
            queue: Shared::new(Queue::new()),
            walked: Shared::new(HashSet::new()),
            caught: Shared::new(HashMap::new()),
            signs: Shared::new(signs),
            started: Instant::now(),
            waited: Duration::ZERO,
        }
    }

    pub fn again(&self, helper: u32) -> Team {
        Team {
            me: helper,
            has_ended: false,
            settings: self.settings,
            given: 0,
            turns: self.turns.again(helper),
            queue: self.queue.again(helper),
            walked: self.walked.again(helper),
            caught: self.caught.again(helper),
            signs: self.signs.again(helper),
            started: self.started,
            waited: Duration::ZERO,
        }
    }

    /// Whether this helper has to end its task.
    #[inline(always)]
    pub fn must_stop(&self) -> bool {
        let stops = self.own_stops().load(Ordering::Relaxed);
        stops != 0 && self.has_reason(stops)
    }

    #[cold]
    #[inline(never)]
    fn has_reason(&self, stops: u32) -> bool {
        if stops & stop::PACE != 0 {
            pace::note(true);
        }
        stops & !stop::PACE != 0
    }

    pub fn measure_pace(&self) {
        self.own_stops().fetch_or(stop::PACE, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn own_stops(&self) -> &AtomicU32 {
        &self.signs.stops[self.me as usize]
    }

    /// Ends what this helper does until `start_cell`.
    pub fn give_up(&self) {
        self.own_stops().fetch_or(stop::CELL, Ordering::Relaxed);
    }

    pub fn start_cell(&self) {
        self.own_stops().fetch_and(!stop::CELL, Ordering::Relaxed);
    }

    /// Helpers are of no use until the end of this evaluation.
    pub fn need_no_help(&self) {
        self.signs.too_deep.store(MOST_TOO_DEEP, Ordering::Relaxed);
    }

    /// See `Turns::serves_main`.
    pub fn serves_main(&self) -> bool {
        let _lock = self.turns.lock();
        self.turns.serves_main(self.me, &self.signs)
    }

    /// A task of this helper has come to `max-call-depth`.
    #[cold]
    pub fn note_too_deep(&self) {
        self.signs.too_deep.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether helpers are of no use until the end of this evaluation.
    #[inline(always)]
    pub fn is_too_deep(&self) -> bool {
        self.signs.too_deep.load(Ordering::Relaxed) >= MOST_TOO_DEEP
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
        queue.results.retain(|task| !is_dropped(task.giver));
        queue.show(&self.signs);
        for (giver, stops) in queue.givers.iter().zip(&self.signs.stops) {
            if giver.is_some_and(is_dropped) {
                stops.fetch_or(stop::TASK, Ordering::Relaxed);
            }
        }
    }

    /// Gives the cells of this task to the helpers before all others, and the turn of the main thread, too. The caller sleeps then
    /// with `watch_asked` until `end_asked`.
    pub fn ask(&mut self, task: Task, area: Area) {
        let giver = Giver { thread: self.me, number: self.given };
        self.given += 1;
        {
            let _lock = self.queue.lock();
            self.queue.asked = Asked { waiting: task.end - task.next, ..Asked::default() };
            self.queue.tasks.push_front(Task { giver, is_asked: true, ..task });
            self.queue.show(&self.signs);
        }
        self.arrange(|turns, signs| {
            turns.lent = 1;
            turns.end_stuck(signs);
            turns.release(signs, area);
        });
    }

    /// One more helper can look at what the others did not take. False if there are too many.
    pub fn lend_turn(&mut self) -> bool {
        let most = self.settings.spare as i32;
        self.arrange(|turns, signs| {
            let can_lend = turns.lent < most;
            if can_lend {
                turns.lent += 1;
                turns.free += 1;
                turns.use_free(signs);
            }
            can_lend
        })
    }

    /// If all helpers that there can be rest, each with a cell that needs much memory, some of them put their task back. Else nobody
    /// takes the cells of `ask`.
    pub fn end_rests_for_asked(&mut self) {
        let waiting = {
            let _lock = self.queue.lock();
            self.queue.asked.waiting
        };
        self.arrange(|turns, signs| {
            if !turns.idle.is_empty() || !turns.ready.is_empty() {
                return;
            }
            let others = turns.resting & !signs.asked.load(Ordering::SeqCst);
            let most = waiting.min(turns.free.max(0) as u32) as usize;
            for next in threads_in(others).take(most) {
                turns.resting &= !(1 << next);
                signs.stops[next as usize].fetch_or(stop::LATER, Ordering::SeqCst);
                turns.start(next);
            }
            turns.show(signs);
        });
    }

    /// Sleeps a short time, or until something has changed.
    pub fn watch_asked(&mut self) -> Asked {
        self.signs.parkers[0].sleep_for(Duration::from_millis(5));
        let _lock = self.queue.lock();
        self.queue.asked
    }

    /// Looks at the helpers that have a cell of `ask`. Those that rest, or wait for one that rests, go on if no other one works
    /// or if `is_late`.
    pub fn look_at_asked(&mut self, is_late: bool) -> Progress {
        self.arrange(|turns, signs| {
            let asked = signs.asked.load(Ordering::SeqCst);
            let guesses = signs.guesses.load(Ordering::SeqCst);
            let needs = |thread: u32, bits: u64| {
                bits >> thread & 1 == 1
                    || turns.owners(turns.waits[thread as usize]).any(|owner| bits >> owner & 1 == 1)
            };
            let rests = |thread: u32| needs(thread, turns.resting);
            let ready = turns.ready.iter().fold(0, |bits, thread| bits | 1 << thread);
            let progress = Progress {
                has_turns: !threads_in(asked).any(|thread| needs(thread, ready)),
                is_sure: !threads_in(asked).any(|thread| needs(thread, guesses)),
            };
            if turns.resting != 0 && (is_late && threads_in(asked).any(rests) || threads_in(asked).all(rests)) {
                turns.end_rests();
                turns.use_free(signs);
            }
            progress
        })
    }

    /// Nobody needs the cells that are not done. The helpers stop soon. After it, the caller needs `Vm::take_thunks`.
    pub fn end_asked(&mut self) {
        let start = Instant::now();
        let is_asked = |giver: Giver, given: u32| giver.thread == 0 && giver.number + 1 == given;
        loop {
            {
                let _lock = self.queue.lock();
                let queue = &mut *self.queue;
                queue.tasks.retain(|task| !task.is_asked);
                queue.show(&self.signs);
                if queue.asked.running == 0 {
                    break;
                }
                for (giver, stops) in queue.givers.iter().zip(&self.signs.stops) {
                    if giver.is_some_and(|giver| is_asked(giver, self.given)) {
                        stops.fetch_or(stop::TASK, Ordering::Relaxed);
                    }
                }
            }
            self.wake_all();
            // Each needs a turn to end, and those that run perhaps never give one.
            self.arrange(|turns, signs| {
                let asked = signs.asked.load(Ordering::SeqCst);
                let (ending, others) =
                    turns.ready.iter().partition::<VecDeque<u32>, _>(|&&next| asked >> next & 1 == 1);
                turns.ready = others;
                ending.into_iter().for_each(|next| turns.start(next));
                turns.show(signs);
            });
            self.signs.parkers[0].sleep_for(Duration::from_millis(1));
            native::host::while_waiting();
            if start.elapsed() > MOST_AWAY {
                self.take_from_those_away(self.signs.asked.load(Ordering::SeqCst));
            }
        }
    }

    /// The main thread goes on at once, also if too many others run. One of them sleeps at the end of its task.
    pub fn take_turn_back(&mut self) -> Area {
        let area = self.arrange(|turns, signs| {
            turns.free -= std::mem::take(&mut turns.lent);
            turns.show(signs);
            turns.areas.pop().unwrap_or_default()
        });
        // Nobody wakes this thread now.
        self.signs.parkers[0].clear();
        area
    }

    /// For a helper that had a cell of `ask`.
    pub fn answer_asked(&mut self, is_decided: bool, has_value: bool, is_thrown: bool) {
        self.end_asked_cell(self.me, is_decided, has_value, is_thrown);
    }

    fn end_asked_cell(&mut self, helper: u32, is_decided: bool, has_value: bool, is_thrown: bool) {
        let _lock = self.queue.lock();
        self.queue.givers[helper as usize] = None;
        self.signs.asked.fetch_and(!(1 << helper), Ordering::SeqCst);
        let asked = &mut self.queue.asked;
        asked.running -= 1;
        asked.open += !has_value as u32;
        asked.thrown += is_thrown as u32;
        asked.is_decided |= is_decided;
        self.signs.parkers[0].wake();
    }

    /// Whether more threads run than may, so that this one has to sleep.
    pub fn is_over_width(&self) -> bool {
        self.signs.is_over.load(Ordering::Relaxed)
    }

    /// From now on, this helper evaluates something that Nix perhaps does not evaluate, or not yet. So the main thread may not wait
    /// for it without an end, in `sleep_as_main` and in `Vm::settle`. The caller gives the result to `end_guess`.
    pub fn start_guess(&self) -> bool {
        let bit = 1 << self.me;
        self.signs.guesses.fetch_or(bit, Ordering::SeqCst) & bit == 0
    }

    pub fn end_guess(&mut self, is_new: bool) {
        if is_new {
            self.signs.guesses.fetch_and(!(1 << self.me), Ordering::SeqCst);
        }
    }

    /// This helper sleeps a short time without a turn, and keeps its thunks. `area` returns with it.
    pub fn rest(&mut self, area: &mut Area) {
        const REST: Duration = Duration::from_millis(2);
        let me = self.me;
        let is_needed = self.arrange(|turns, signs| {
            let is_needed = turns.serves_main(me, signs);
            if !is_needed {
                turns.resting |= 1 << me;
                turns.release(signs, std::mem::take(area));
            }
            is_needed
        });
        if is_needed {
            return;
        }
        if self.signs.parkers[me as usize].sleep_for(REST) {
            // The signal was for the new turn.
            let _lock = self.turns.lock();
            *area = self.turns.handed[me as usize].take().expect("a turn");
            return;
        }
        let own = self.arrange(|turns, signs| {
            if turns.resting >> me & 1 == 0 {
                return None;
            }
            turns.resting &= !(1 << me);
            if turns.free <= 0 {
                turns.ready.push_back(me);
                turns.show(signs);
                return None;
            }
            turns.free -= 1;
            turns.show(signs);
            Some(turns.areas.pop().unwrap_or_default())
        });
        *area = own.unwrap_or_else(|| self.sleep().expect("a turn"));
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

    /// Whether the main thread sleeps, and nobody has taken some of the cells that it needs.
    #[inline(always)]
    pub fn is_asking(&self) -> bool {
        self.signs.is_asking.load(Ordering::Relaxed)
    }

    /// The number of a new helper, if one more is of use now. The caller starts it.
    pub fn needs_helper(&mut self) -> Option<u32> {
        let _lock = self.turns.lock();
        let turns = &mut *self.turns;
        let number = turns.helpers.len() as u32 + 1;
        let helpers = number - 1 - turns.lost.count_ones();
        let is_asking = self.signs.is_asking.load(Ordering::SeqCst);
        let has_nobody = turns.idle.is_empty() && turns.ready.is_empty();
        let has_tasks = self.signs.queued.load(Ordering::Relaxed) != 0;
        let width = turns.width.load(Ordering::Relaxed);
        let (is_needed, spare) = match is_asking {
            true => (has_nobody && turns.free > 0, self.settings.spare * 2),
            false => (helpers + 1 < width || has_nobody && has_tasks, self.settings.spare),
        };
        if !is_needed || helpers + 1 >= width + spare || number >= MAX_THREADS as u32 {
            return None;
        }
        turns.helpers.push(None);
        Some(number)
    }

    /// Keeps a new helper for `end`.
    pub fn add_helper(&mut self, number: u32, helper: Helper) {
        let _lock = self.turns.lock();
        self.turns.helpers[number as usize - 1] = Some(helper);
    }

    /// Lets more threads run, for a set of many results.
    pub fn widen(&mut self) {
        let most = self.settings.most;
        self.arrange(|turns, signs| {
            turns.free += (most - turns.width.swap(most, Ordering::Relaxed)) as i32;
            turns.use_free(signs);
        });
    }

    /// How many threads can run at the same time now.
    pub fn width(&self) -> u32 {
        self.turns.width.load(Ordering::Relaxed)
    }

    pub fn taken(&self) -> u64 {
        let _lock = self.queue.lock();
        self.queue.taken
    }

    /// Gives cells to the helpers, if they do not have much to do already.
    pub fn push(&mut self, task: Task) {
        if self.signs.queued.load(Ordering::Relaxed) >= MOST_TASKS && task.how != How::Work && self.me != 0 {
            return;
        }
        let giver = Giver { thread: self.me, number: self.given };
        self.given += 1;
        self.queue_task(Task { giver, ..task }, Queue::add);
    }

    pub fn push_first(&mut self, task: Task) {
        let giver = Giver { thread: self.me, number: self.given };
        self.given += 1;
        self.queue_task(Task { giver, ..task }, Queue::add_first);
    }

    /// Gives the rest of a task back, which was the oldest one.
    pub fn give_back(&mut self, rest: Task) {
        self.queue_task(rest, Queue::add_first);
    }

    fn queue_task(&mut self, task: Task, add: fn(&mut Queue, Task)) {
        {
            let _lock = self.queue.lock();
            add(&mut self.queue, task);
            self.queue.show(&self.signs);
            if self.queue.is_closed {
                return;
            }
        }
        if self.signs.room.load(Ordering::SeqCst) == 0 {
            return;
        }
        let parts = (task.end - task.next).div_ceil(self.settings.batch);
        self.arrange(|turns, signs| {
            for _ in 0..parts.min(turns.free.max(0) as u32) {
                let Some(next) = turns.take_idle() else { break };
                turns.start(next);
            }
            turns.show(signs);
        });
    }

    /// Gives the results of the whole evaluation to the helpers, without the first one. False if there are others.
    pub fn open_results(&mut self, task: Task) -> bool {
        let giver = Giver { thread: self.me, number: self.given };
        let task = Task { giver, is_result: true, ..task };
        let width = self.width();
        self.with_results(|results| results.open(task, width, Bytes::now()))
    }

    /// The main thread comes to the result `i`. True: it has no room before a collection.
    pub fn pass_result(&mut self, i: u32, is_new: bool) -> bool {
        let passed = self.with_results(|results| results.pass(i, is_new, Bytes::now()));
        passed.far.into_iter().for_each(ahead::note_next_result);
        passed.is_full
    }

    /// The main thread gives its turn away until no helper has a result, but not for long: one of them perhaps never ends, and
    /// Nix can find an error before it.
    pub fn wait_for_results(&mut self, area: Area) -> Area {
        let (start, most) = (Instant::now(), MOST_PATIENCE + self.started.elapsed() / 8);
        self.arrange(|turns, signs| {
            turns.lent = 1;
            turns.release(signs, area);
        });
        while self.has_results() && start.elapsed() < most && !native::host::was_stopped() {
            self.signs.parkers[0].sleep_for(Duration::from_millis(2));
        }
        self.take_turn_back()
    }

    /// The main thread has them all, or an error.
    pub fn close_results(&mut self) {
        self.with_results(Results::close);
    }

    /// The small result of this helper has made so many bytes. False if there is no room for one more large result.
    pub fn grow_result(&mut self, bytes: usize) -> bool {
        self.with_results(|results| results.grow(bytes, Bytes::now()))
    }

    /// This helper has to stop in the middle of its large result.
    pub fn note_lost_result(&mut self, task: &Task) {
        self.with_results(|results| results.note_lost(task, Bytes::now()));
    }

    /// See `Results::rest`.
    pub fn rest_results(&mut self) {
        self.with_results(Results::rest);
    }

    /// A helper has ended so many of its results, the last one with so many bytes. It goes on with none of them.
    pub fn end_result(&mut self, task: &Task, ended: usize, bytes: usize) {
        self.with_results(|results| results.end(task, ended, bytes, Bytes::now()));
        self.arrange(|turns, signs| turns.use_free(signs));
    }

    pub fn set_goal(&mut self, bytes: usize) {
        self.with_results(|results| results.set_goal(bytes, Bytes::now()));
    }

    fn with_results<T>(&mut self, change: impl FnOnce(&mut Results) -> T) -> T {
        let _lock = self.queue.lock();
        let result = change(&mut self.queue.results);
        self.queue.results.show(&self.signs.results, Bytes::now());
        self.queue.show(&self.signs);
        result
    }

    /// Whether a collection waits for the end of a result.
    pub fn waits_for_result(&self) -> bool {
        self.signs.results.may_wait(Bytes::now())
    }

    /// See `Limits::most_bytes`.
    pub fn room_for_results(&self) -> usize {
        self.signs.results.most_bytes()
    }

    /// See `Limits::are_large`.
    pub fn are_results_large(&self) -> bool {
        self.signs.results.are_large()
    }

    /// Whether a helper has a result now.
    pub fn has_results(&self) -> bool {
        self.signs.results.has_running()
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
    /// `place` = where it failed.
    pub fn note_caught(&mut self, thunk: Word, place: u64) {
        let _lock = self.caught.lock();
        let known = self.caught.entry(thunk).or_insert(Some(place));
        *known = known.filter(|&known| known == place);
    }

    /// The same in the second pass. If there was only one place, the thunk has the right traces now.
    pub fn catch_again(&mut self, thunk: Word, place: u64) {
        let _lock = self.caught.lock();
        if self.caught.get(&thunk) == Some(&Some(place)) {
            self.caught.remove(&thunk);
        }
    }

    /// During a pause. `renew` gives the new word of what is live. Nobody needs a task for a dead value.
    pub fn move_words(&mut self, renew: &dyn Fn(Word) -> Option<Word>) {
        self.walked.clear();
        let caught = std::mem::take(&mut *self.caught);
        *self.caught = caught.into_iter().filter_map(|(thunk, place)| Some((renew(thunk)?, place))).collect();
        let stays = |task: &mut Task| renew(task.source).map(|source| task.source = source).is_some();
        // Those of `kept_words` have their new words already. The roots have no numbers any more, but their cells give the same tasks
        // away again.
        self.queue.tasks.retain_mut(|task| task.is_kept || task.root == 0 && stays(task));
        self.queue.results.retain(stays);
    }

    /// During a pause.
    pub fn kept_words(&mut self) -> impl Iterator<Item = &mut Word> {
        self.queue.tasks.iter_mut().filter(|task| task.is_kept).map(|task| &mut task.source)
    }

    pub fn was_caught(&self, thunk: Word) -> bool {
        let _lock = self.caught.lock();
        self.caught.contains_key(&thunk)
    }

    /// The oldest task, or `None` if there is none or another thread uses the queue. The caller gives back what is too much for
    /// it.
    pub fn take(&mut self) -> Option<Task> {
        if self.signs.queued.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let _lock = self.queue.try_lock()?;
        let queue = &mut *self.queue;
        let is_asked = queue.has_asked();
        if queue.is_closed && !(is_asked && self.signs.has_room_for_asked()) {
            queue.show(&self.signs);
            return None;
        }
        let is_usual = self.me < self.settings.most + self.settings.spare;
        let start_result = |results: &mut Results| is_usual.then(|| results.start(Bytes::now())).flatten();
        let are_first = is_usual && !is_asked && queue.results.are_first(Bytes::now());
        let task = match are_first {
            true => start_result(&mut queue.results),
            false => queue.tasks.pop_front_if(|task| is_usual || task.is_asked),
        };
        let Some(mut task) = task.or_else(|| start_result(&mut queue.results)) else {
            queue.show(&self.signs);
            return None;
        };
        if task.is_asked {
            if task.next + 1 < task.end {
                queue.tasks.push_front(Task { next: task.next + 1, ..task });
                task.end = task.next + 1;
            }
            queue.asked.waiting -= 1;
            queue.asked.running += 1;
            self.signs.asked.fetch_or(1 << self.me, Ordering::SeqCst);
        }
        queue.taken += 1;
        queue.givers[self.me as usize] = Some(task.giver);
        self.signs.stops[self.me as usize].fetch_and(stop::ALL | stop::PACE, Ordering::Relaxed);
        queue.show(&self.signs);
        Some(task)
    }

    /// Whether the helpers have to end their tasks now, but one of them can go on with each task later.
    pub fn is_pausing(&self) -> bool {
        self.own_stops().load(Ordering::Relaxed) & (stop::ALL | stop::LATER) != 0 || !self.has_room()
    }

    fn is_pause(&self) -> bool {
        self.own_stops().load(Ordering::Relaxed) & stop::ALL != 0 || !self.has_room()
    }

    /// Whether nobody goes on with the task of this helper. See `drop_tasks`.
    pub fn is_task_over(&self) -> bool {
        self.own_stops().load(Ordering::Relaxed) & stop::TASK != 0
    }

    /// Keeps the rest of a task while `is_pausing`.
    pub fn put_back(&mut self, rest: Task) {
        let _lock = self.queue.lock();
        if self.is_task_over() {
            return;
        }
        self.queue.add_first(rest);
        self.queue.is_closed = self.is_pause();
        self.queue.show(&self.signs);
    }

    /// Lets the helpers work if they may.
    fn open(&mut self) {
        {
            let _lock = self.queue.lock();
            self.queue.is_closed = self.is_pause();
            self.queue.show(&self.signs);
            if self.queue.is_closed {
                return;
            }
        }
        self.arrange(|turns, signs| turns.use_free(signs));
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
        let parker = &self.signs.parkers[self.me as usize];
        if self.me == 0 {
            // Only this thread can end the others, for a host that wants the end.
            while !parker.sleep_for(Duration::from_millis(50)) {
                native::host::while_waiting();
            }
        } else {
            parker.sleep();
        }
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
            let Some(next) = turns.take_ready(signs) else { return Some(area) };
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
        let patience = if me == 0 { self.patience() } else { Duration::ZERO };
        let needs_no_sleep = self.arrange(|turns, signs| {
            if turns.is_cycle(me, thunk) || me == 0 && patience.is_zero() && turns.has_guess(thunk, signs) {
                return Some(Waited::Cycle);
            }
            if !ask_owner(thunk) {
                return Some(Waited::Changed);
            }
            turns.waits[me as usize] = thunk;
            if turns.resting != 0 {
                turns.end_rests();
            }
            turns.release(signs, std::mem::take(area));
            None
        });
        needs_no_sleep.unwrap_or_else(|| {
            if me == 0 {
                return self.sleep_as_main(patience, area);
            }
            *area = self.sleep().expect("no helper waits when all of them end");
            Waited::Changed
        })
    }

    /// How long the main thread waits for a guess now. What it waits for nothing is only a small part of the evaluation.
    fn patience(&self) -> Duration {
        let all = MOST_PATIENCE + self.started.elapsed() / 8;
        all.saturating_sub(self.waited).min(MOST_PATIENCE)
    }

    /// The main thread sleeps until its thunk has changed. A guess can go on for ever, so it waits only so long for one. Then it
    /// takes the thunk, as after a `Cycle`.
    fn sleep_as_main(&mut self, patience: Duration, area: &mut Area) -> Waited {
        const STEP: Duration = Duration::from_millis(5);
        let mut waited = Duration::ZERO;
        loop {
            if self.signs.parkers[0].sleep_for(STEP) {
                let _lock = self.turns.lock();
                *area = self.turns.handed[0].take().expect("a turn");
                return Waited::Changed;
            }
            native::host::while_waiting();
            let own = self.arrange(|turns, signs| {
                if !turns.has_guess(turns.waits[0], signs) {
                    return None;
                }
                waited += STEP;
                if waited < patience {
                    return None;
                }
                turns.waits[0] = 0;
                // As in `take_turn_back`, more threads can run now than may.
                turns.free -= 1;
                turns.show(signs);
                Some(turns.areas.pop().unwrap_or_default())
            });
            if let Some(own) = own {
                self.waited += waited;
                *area = own;
                return Waited::Cycle;
            }
        }
    }

    /// Wakes the threads that wait for this thunk, which is not busy now. The main thread gets a turn first, or the one that it
    /// waits for.
    #[cold]
    #[inline(never)]
    pub fn wake_waiters(&mut self, thunk: Word, area: &mut Area) {
        let me = self.me;
        let is_replaced = self.arrange(|turns, signs| {
            turns.end_waits(|waited| waited == thunk);
            turns.use_free(signs);
            let is_main_ready = turns.ready.front() == Some(&0);
            let next = if is_main_ready { turns.ready.pop_front() } else { turns.take_needed() };
            if let Some(next) = next {
                turns.hand(next, std::mem::take(area));
                turns.ready.push_front(me);
                turns.show(signs);
            }
            next.is_some()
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
            turns.left |= 1 << me;
            // Those that wait for this thread look at its thunk again.
            turns.end_waits(|_| true);
            turns.release(signs, Area::default());
        });
        let forever = Parker::new();
        loop {
            forever.sleep();
        }
    }

    pub fn lost(&self) -> u32 {
        self.turns.lost.count_ones()
    }

    pub fn has_lost(&self) -> bool {
        self.turns.lost != 0
    }

    /// Whether a helper has left in the middle of an operation.
    pub fn has_left(&self) -> bool {
        self.turns.left != 0
    }

    /// Helpers that are in a function of the host for a long time do not come back, and others get their turns. `only` has a bit for
    /// each helper that has to end.
    #[cold]
    fn take_from_those_away(&mut self, only: u64) {
        let away: Vec<(u32, *mut Vm)> = {
            let _lock = self.turns.lock();
            let turns = &*self.turns;
            let helpers = (1..).zip(&turns.helpers).filter(|&(number, _)| only & !turns.lost & 1 << number != 0);
            let away = helpers.filter_map(|(number, helper)| Some((number, helper.as_ref()?)));
            away.filter(|(_, helper)| helper.seat.take()).map(|(number, helper)| (number, helper.vm)).collect()
        };
        for (number, vm) in away {
            // SAFETY: its thread sleeps for ever, and never dropped it.
            let area = unsafe { (*vm).heap.take_area() };
            if self.signs.asked.load(Ordering::SeqCst) >> number & 1 == 1 {
                self.end_asked_cell(number, false, false, false);
            }
            self.signs.guesses.fetch_and(!(1 << number), Ordering::SeqCst);
            self.arrange(|turns, signs| {
                turns.lost |= 1 << number;
                turns.gone |= 1 << number;
                turns.release(signs, area);
            });
        }
    }

    /// The helpers that `take_from_those_away` ended after the last call. The main thread takes their thunks.
    pub(crate) fn take_gone(&mut self) -> Vec<(u32, *mut Vm)> {
        let _lock = self.turns.lock();
        let gone = std::mem::take(&mut self.turns.gone);
        threads_in(gone)
            .filter_map(|thread| Some((thread, self.turns.helpers[thread as usize - 1].as_ref()?.vm)))
            .collect()
    }

    /// See `par::wait_idle`, and `stop_all`.
    pub(super) fn wait_idle(&mut self, patience: Duration) {
        self.stop_all(patience);
        {
            let _lock = self.queue.lock();
            self.queue.tasks.clear();
            self.queue.results.close();
            self.queue.works.clear();
            self.queue.results.show(&self.signs.results, Bytes::now());
            self.queue.show(&self.signs);
        }
        self.signs.too_deep.store(0, Ordering::Relaxed);
        self.go_on();
    }

    fn go_on(&mut self) {
        self.signs.stops.iter().for_each(|stops| _ = stops.fetch_and(!stop::ALL, Ordering::SeqCst));
        self.open();
    }

    /// Until `go_on`, no helper works. One that is in a function of the host for longer than `patience` is lost.
    fn stop_all(&mut self, patience: Duration) {
        self.signs.stops.iter().for_each(|stops| _ = stops.fetch_or(stop::ALL, Ordering::SeqCst));
        {
            let _lock = self.queue.lock();
            self.queue.is_closed = true;
            self.queue.show(&self.signs);
        }
        let (mut tries, start) = (0, Instant::now());
        while !self.is_idle() {
            self.wake_all();
            tries += 1;
            if tries < 100 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(50));
                native::host::while_waiting();
                if tries % 32 == 0 && start.elapsed() > patience {
                    self.take_from_those_away(u64::MAX);
                }
            }
        }
        // The memory of these values can have others after this, and nobody has ended these walks.
        let _lock = self.walked.lock();
        self.walked.clear();
    }

    /// The main thread wants helpers to end, but some wait for a thunk or rest.
    fn wake_all(&mut self) {
        self.arrange(|turns, signs| {
            for thread in 1..MAX_THREADS {
                let thunk = std::mem::take(&mut turns.waits[thread]);
                if thunk != 0 {
                    forget_question(thunk);
                    turns.ready.push_back(thread as u32);
                }
            }
            turns.end_rests();
            turns.use_free(signs);
        });
    }

    /// Only the main thread goes on. It can be in the middle of an evaluation, and has no lock. The result is the parts of the
    /// heap that nobody has now, or `None` if a helper has left and kept its part.
    pub fn pause(&mut self) -> Option<Vec<Area>> {
        self.stop_all(MOST_AWAY);
        if self.has_left() {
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

    /// The same for the helpers with a cell of `ask`, while the main thread waits for them. 0: the usual limit.
    pub fn set_room_for_asked(&mut self, bytes: usize) {
        self.signs.heap_for_asked.store(bytes, Ordering::Relaxed);
    }

    pub fn has_room(&self) -> bool {
        let most = self.signs.heap.load(Ordering::Relaxed);
        let is_asked = || self.signs.asked.load(Ordering::Relaxed) >> self.me & 1 == 1;
        ahead::heap_bytes() <= most
            || most != 0 && self.waits_for_result()
            || is_asked() && self.signs.has_room_for_asked()
    }

    /// The end of a pause. Each helper forgets the words that it has: see `is_other_pause`.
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
        turns.free == turns.width.load(Ordering::Relaxed) as i32 - 1
            && turns.ready.is_empty()
            && turns.resting == 0
            && turns.waits.iter().all(|&thunk| thunk == 0)
    }

    /// Ends all helpers. After this, there is one thread.
    pub fn end(&mut self) {
        if std::mem::replace(&mut self.has_ended, true) {
            return;
        }
        self.wait_idle(MOST_AWAY_AT_END);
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
                let _ = helper.thread.join();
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

fn threads_in(bits: u64) -> impl Iterator<Item = u32> {
    (0..MAX_THREADS as u32).filter(move |thread| bits >> thread & 1 == 1)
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
        assert_eq!([0, 1, 2, 4, 6, 64].map(counts), [(1, 1), (1, 1), (2, 2), (4, 4), (6, 6), (8, 8)]);
        for count in [1, 8, 1000] {
            let settings = Settings::with_threads(count);
            assert!(settings.width + settings.spare <= MAX_THREADS as u32);
        }
    }

    #[test]
    fn helpers_take_the_newest_task_of_the_main_thread() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let team = &mut vm.par.team;
        for (source, end) in [(2, 1), (1, 7)] {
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
    fn the_main_thread_pushes_the_last_task_out_of_a_full_queue() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let team = &mut vm.par.team;
        for source in 0..MOST_TASKS + 2 {
            team.push(Task::new(How::Value, source, 0..1));
        }
        let tasks: Vec<_> = std::iter::from_fn(|| team.take()).map(|task| task.source).collect();
        assert_eq!(tasks, (2..MOST_TASKS + 2).rev().collect::<Vec<_>>());
    }

    #[test]
    fn a_full_queue_keeps_only_what_nobody_can_make_again() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let team = &mut vm.par.team;
        team.push_first(Task { is_kept: true, ..Task::new(How::Value, 7, 0..1) });
        team.push_work(Box::new(|| true));
        (0..4 * MOST_TASKS).for_each(|source| team.push(Task::new(How::Value, source, 0..1)));
        assert_eq!(team.queue.tasks.len(), MOST_TASKS as usize);
        assert!(team.queue.tasks.iter().any(|task| task.is_kept));
        assert!(team.take().is_some_and(|task| task.how == How::Work), "it does not wait without an end");
    }

    #[test]
    fn a_pause_keeps_the_tasks_for_live_values() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let team = &mut vm.par.team;
        for source in [2, 1] {
            team.push(Task::new(How::Value, source, 0..1));
        }
        team.set_room(0);
        assert!(team.take().is_none());
        team.set_room(usize::MAX);
        let first = team.take().expect("a task");
        assert!(team.pause().is_some());
        team.put_back(Task { stops: 1, ..first });
        assert!(team.take().is_none());
        team.move_words(&|source| (source == 1).then_some(3));
        team.resume();
        let left: Vec<_> = std::iter::from_fn(|| team.take()).map(|task| (task.source, task.stops)).collect();
        assert_eq!(left, [(3, 1)]);
    }

    fn owned(vm: &mut crate::vm::Vm, owner: u32) -> Word {
        let thunk = vm.heap.thunk(1, 0);
        unsafe { *at(thunk) = 1 << 2 | state::BUSY | owner << super::super::OWNER_SHIFT };
        thunk
    }

    #[test]
    fn the_main_thread_does_not_wait_for_a_result_without_an_end() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let team = &mut vm.par.team;
        // Nobody works for this one, so it never ends.
        team.queue.results.set_goal(1 << 29, Bytes::now());
        assert!(team.queue.results.open(Task::new(How::Json, EMPTY_LIST, 1..2), 4, Bytes::now()));
        let task = team.with_results(|results| results.start(Bytes::now())).expect("a task");
        assert!(team.has_results());
        team.wait_for_results(Area::default());
        assert!(team.has_results());
        team.end_result(&task, 0, 0);
        team.close_results();
    }

    #[test]
    fn a_helper_that_only_guesses_does_not_serve_the_main_thread() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let (first, second) = (owned(&mut vm, 1), owned(&mut vm, 2));
        let team = &mut vm.par.team;
        (team.turns.waits[0], team.turns.waits[1]) = (first, second);
        let serves = [0, 1 << 2, 1 << 1].map(|guesses| {
            team.signs.guesses.store(guesses, Ordering::SeqCst);
            [1, 2, 3].map(|thread| team.turns.serves_main(thread, &team.signs))
        });
        // The end of the test waits for all helpers.
        team.signs.guesses.store(0, Ordering::SeqCst);
        (team.turns.waits[0], team.turns.waits[1]) = (0, 0);
        assert_eq!(serves, [[true, true, false], [true, false, false], [false; 3]]);
    }

    #[test]
    fn a_thread_for_the_main_thread_gets_the_next_turn() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let (first, second) = (owned(&mut vm, 1), owned(&mut vm, 2));
        let team = &mut vm.par.team;
        let (turns, signs) = (&mut *team.turns, &*team.signs);
        let free = turns.free;
        // Others run and never end, and too many of them do.
        (turns.waits[0], turns.waits[1], turns.free) = (first, second, -1);
        turns.ready.extend([3, 2]);
        turns.release(signs, Area::default());
        assert_eq!((turns.free, turns.woken, &turns.ready), (-1, 1 << 2, &VecDeque::from([3])));
        // The same for a thread with a cell of `ask`.
        turns.waits[0] = 0;
        turns.ready = VecDeque::from([3, 1, 2]);
        signs.asked.store(1 << 1, Ordering::SeqCst);
        assert_eq!(
            [turns.take_ready(signs), turns.take_ready(signs), turns.take_ready(signs)],
            [Some(1), Some(2), Some(3)]
        );
        signs.asked.store(0, Ordering::SeqCst);
        (turns.waits[1], turns.woken, turns.free) = (0, 0, free);
        turns.handed[2] = None;
    }

    #[test]
    fn the_main_thread_knows_how_its_helpers_go_on() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let second = owned(&mut vm, 2);
        let team = &mut vm.par.team;
        let free = team.turns.free;
        let progress = |has_turns, is_sure| Progress { has_turns, is_sure };
        team.signs.asked.store(1 << 1, Ordering::SeqCst);
        team.turns.waits[1] = second;
        assert_eq!(team.look_at_asked(true), progress(true, true));
        team.signs.guesses.store(1 << 2, Ordering::SeqCst);
        assert_eq!(team.look_at_asked(true), progress(true, false));
        team.signs.guesses.store(0, Ordering::SeqCst);
        (team.turns.free, team.turns.resting) = (0, 1 << 2 | 1 << 3);
        team.turns.waits[1] = 0;
        team.look_at_asked(true);
        assert_eq!(team.turns.resting, 1 << 2 | 1 << 3);
        team.turns.waits[1] = second;
        team.look_at_asked(false);
        assert_eq!(team.turns.resting, 0);
        assert_eq!(team.look_at_asked(true), progress(false, true));
        team.turns.ready.clear();
        (team.turns.waits[1], team.turns.free) = (0, free);
        team.signs.asked.store(0, Ordering::SeqCst);
    }

    #[test]
    fn a_thunk_of_a_waiting_or_lost_thread_is_a_cycle() {
        let (_lock, mut vm) = vm_with(Options { threads: many(4), ..Options::default() });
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
