//! The results of the whole evaluation, such as many systems in one set. A helper takes one if there is no other task.
//!
//! A NixOS system makes about 300 MB, nearly all of it garbage, and a helper that has to stop in the middle of one loses its work.
//! So only as many large results start between two collections as the heap has room for. A collection waits until the main thread is
//! between two results and no helper has one. Small results are an ordinary task. What the last ones needed decides how the next one
//! starts, because a set can have both.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::schedule::Task;
use crate::ahead;
use crate::sys;

/// How many large ones run at the same time, with that of the main thread. The other threads do the tasks of these results. If more
/// run, they do not end sooner, and the heap has no room for them: they stop, and start again.
fn most_of(width: u32) -> u32 {
    (width / 2).clamp(2, 4)
}
pub(crate) const LARGE: usize = 32 << 20;
/// The size of the next result is the mean of so many.
const LAST: usize = 8;

/// If the goal of the heap is smaller than this, a large result can start until the heap has so much, and a collection waits for the
/// end of a result until it has so much. Then the whole program stays below 1 GiB.
const ROOM_TO_START: usize = 640 << 20;
const ROOM_TO_END: usize = 800 << 20;

fn room_to_start() -> usize {
    sys::part_of_memory(ROOM_TO_START, 60)
}

pub(crate) fn room_to_end() -> usize {
    sys::part_of_memory(ROOM_TO_END, 75)
}

/// A helper that cannot evaluate a large result has perhaps come too early: the main thread has to ask the host something first.
/// Then nobody starts one until the main thread comes to the next result, or for so long. After this time only one helper tries it,
/// and after each trial that fails, the time doubles.
const FIRST_REST: Duration = Duration::from_millis(20);
/// With 2 or 3 threads, a result that a helper gives back costs more time than one that it ends saves. If the store does not have the
/// source of all systems, no helper ends one: only the main thread can ask for it. After so many, they do other tasks.
const MOST_LOST: u32 = 2;

#[derive(Clone, Copy)]
pub(super) struct Bytes {
    /// All that the evaluator has made until now.
    made: usize,
    /// What is in the heap.
    heap: usize,
    /// What the helpers have made for results that the main thread has not come to.
    far: usize,
}

impl Bytes {
    pub fn now() -> Bytes {
        Bytes { made: ahead::all_bytes(), heap: ahead::heap_bytes(), far: ahead::far_bytes() }
    }
}

/// What the main thread has to know about the next result.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Passed {
    /// How much of what the helpers have made can be for this one and later ones, if they are large.
    pub far: Option<usize>,
    /// The main thread has to evaluate it, and the heap has no room for it before a collection.
    pub is_full: bool,
}

/// `Bytes::made` at the start of each result that a helper evaluates now. If one ends, it is the oldest one, more or less.
struct Running(VecDeque<usize>);

impl Running {
    fn count(&self) -> u32 {
        self.0.len() as u32
    }

    fn start(&mut self, now: Bytes) {
        self.0.push_back(now.made);
    }

    fn end(&mut self) {
        self.0.pop_front().expect("a result that runs");
    }
}

pub(super) struct Results {
    /// Those that nobody has started, in the order of the main thread.
    waiting: VecDeque<Task>,
    /// The number of the last one, and 1. 0: the main thread evaluates no results.
    end: u32,
    most: u32,
    /// How many have ended, and `Bytes::made` at the ends of the last ones and at the start.
    ended: usize,
    ends: [usize; LAST],
    first: usize,
    /// The main thread evaluates one itself.
    has_own: bool,
    /// The large ones that helpers have now, and how many of all large ones have started after the last collection.
    running: Running,
    new: u32,
    /// In the heap after the last collection.
    base: usize,
    /// One has needed more than this. It counts until so many have ended.
    least: usize,
    least_until: usize,
    /// The bytes of one that was large, more or less.
    large: usize,
    goal: usize,
    /// A helper has started one.
    is_helped: bool,
    /// See `FIRST_REST`. `None`: the last one has ended.
    rest: Option<(Instant, Duration)>,
    /// The last one started after a rest.
    is_trial: bool,
    /// How many more large ones the helpers may give back. See `MOST_LOST`.
    chances: u32,
}

impl Results {
    pub const fn new() -> Results {
        Results {
            waiting: VecDeque::new(),
            end: 0,
            most: 0,
            ended: 0,
            ends: [0; LAST],
            first: 0,
            has_own: false,
            running: Running(VecDeque::new()),
            new: 0,
            base: 0,
            least: 0,
            least_until: 0,
            large: 0,
            goal: usize::MAX,
            is_helped: false,
            rest: None,
            is_trial: false,
            chances: 0,
        }
    }

    /// The main thread starts with the first result, and `task` is all others. False if there are results already.
    pub fn open(&mut self, task: Task, width: u32, now: Bytes) -> bool {
        if self.is_open() {
            return false;
        }
        (self.end, self.most) = (task.end, most_of(width));
        self.chances = if width < 4 { MOST_LOST } else { u32::MAX };
        (self.ended, self.has_own, self.new, self.is_helped) = (0, true, 1, false);
        (self.least, self.least_until, self.large, self.rest) = (0, 0, 0, None);
        (self.first, self.base) = (now.made, now.heap);
        self.waiting.push_back(task);
        true
    }

    pub fn close(&mut self) {
        self.waiting.clear();
        self.end = 0;
    }

    /// The bytes of one of the last results, or 0 if none has ended. Those that run now have done one half, more or less.
    fn measured(&self, now: Bytes) -> usize {
        let bytes = match self.ended {
            0 => return 0,
            LAST.. => now.made.saturating_sub(self.ends[self.ended % LAST]) / LAST,
            _ => {
                now.made.saturating_sub(self.first) * 2
                    / (2 * self.ended + (self.running.count() + self.has_own as u32) as usize)
            }
        };
        bytes.max(1)
    }

    /// The bytes that the next one can need, or 0 if nobody knows it yet.
    fn each(&self, now: Bytes) -> usize {
        self.measured(now).max(if self.ended < self.least_until { self.least } else { 0 })
    }

    fn are_small(&self, now: Bytes) -> bool {
        (1..LARGE).contains(&self.each(now))
    }

    /// Whether they come before the tasks that they have made.
    pub fn are_first(&self, now: Bytes) -> bool {
        !self.waiting.is_empty() && self.are_small(now)
    }

    /// Results that are not so large end sooner, so they need less room: that of so many.
    fn most_bytes(&self, most: usize, each: usize, count: usize) -> usize {
        let room = if each == 0 { usize::MAX } else { each.saturating_mul(count) };
        self.goal.saturating_add(room).min(most).max(self.goal)
    }

    /// Whether one more has room, after those that run now have ended.
    fn has_room(&self, now: Bytes) -> bool {
        let each = self.each(now);
        let started = self.base.saturating_add(each.saturating_mul(self.new as usize));
        let running = (self.running.count() + self.has_own as u32) as usize;
        let running = now.heap.saturating_add(self.large.max(each).saturating_mul(running) / 2);
        started.max(running).saturating_add(each) <= self.most_bytes(room_to_start(), each, 5)
    }

    pub fn may_start(&self, now: Bytes) -> bool {
        let is_ready = || match self.rest {
            Some((start, rest)) => self.running.count() == 0 && start.elapsed() >= rest,
            None => true,
        };
        let has_place = || self.running.count() + (self.has_own as u32) < self.most && self.has_room(now);
        let has_turn = || self.chances > 0 && has_place() && is_ready();
        // Among small ones there can be large ones.
        let may_start_small = || self.are_small(now) && (self.running.count() == 0 || self.has_room(now));
        !self.waiting.is_empty() && (may_start_small() || has_turn())
    }

    /// The next one, for a helper. If they are small, all others, and the helper gives most of them back.
    pub fn start(&mut self, now: Bytes) -> Option<Task> {
        if !self.may_start(now) {
            return None;
        }
        let task = self.waiting.pop_front()?;
        self.is_helped = true;
        if self.are_small(now) {
            return Some(Task { is_far: false, ..task });
        }
        if task.next + 1 < task.end {
            self.waiting.push_front(Task { next: task.next + 1, ..task });
        }
        self.new += 1;
        self.running.start(now);
        self.is_trial = self.rest.is_some();
        Some(Task { end: task.next + 1, is_far: true, ..task })
    }

    fn note_ends(&mut self, count: usize, now: Bytes) {
        for _ in 0..count.min(LAST) {
            self.ends[self.ended % LAST] = now.made;
            self.ended += 1;
        }
    }

    /// A helper has no more to do for a task from here. So many of its results have ended, and the last one has made so many bytes.
    pub fn end(&mut self, task: &Task, ended: usize, bytes: usize, now: Bytes) {
        if task.is_far {
            self.running.end();
        }
        self.note_ends(ended, now);
        if ended > 0 && task.is_far && bytes >= LARGE {
            self.large = bytes.max(self.large / 2);
            self.chances = self.chances.saturating_add(1);
        }
        if ended > 0 {
            self.rest = None;
        }
    }

    /// A helper cannot evaluate its large one now. It gives it back, and calls `end`.
    pub fn rest(&mut self) {
        // The heap got nothing from it that counts.
        self.new = self.new.saturating_sub(1);
        self.chances = self.chances.saturating_sub(1);
        // Others that started together with it change nothing.
        let next = self.rest.map_or(FIRST_REST, |(_, rest)| if self.is_trial { rest * 2 } else { rest });
        self.rest = Some((Instant::now(), next));
    }

    /// Gives back what a helper has not started.
    pub fn give_back(&mut self, task: Task) {
        let place = self.waiting.iter().position(|other| other.next > task.next).unwrap_or(self.waiting.len());
        if self.end != 0 {
            self.waiting.insert(place, task);
        }
    }

    /// The heap had no room for a large result. The helper calls `end`, too.
    pub fn note_lost(&mut self, task: &Task, now: Bytes) {
        // Each one that started after the last collection has a part of the heap. After a second stop, it needs more than that.
        let part = now.heap / self.new.max(1) as usize;
        self.keep_least(part << (task.stops.clamp(1, 8) - 1));
    }

    /// One of a small task has made so many bytes. If it may go on, `end` gets it as a large one.
    pub fn grow(&mut self, bytes: usize, now: Bytes) -> bool {
        self.keep_least(bytes);
        // It has perhaps done one half.
        self.large = self.large.max(2 * bytes);
        let has_room = self.running.count() + (self.has_own as u32) < self.most && self.has_room(now);
        if has_room {
            self.new += 1;
            self.running.start(now);
        }
        has_room
    }

    fn keep_least(&mut self, bytes: usize) {
        if self.ended >= self.least_until {
            self.least = 0;
        }
        self.least = self.least.max(bytes);
        self.least_until = self.ended + LAST;
    }

    /// The main thread comes to the result `i`. `is_new`: nobody has started it, as far as its thunk shows.
    pub fn pass(&mut self, i: u32, is_new: bool, now: Bytes) -> Passed {
        if self.end == 0 || i == 0 {
            return Passed::default();
        }
        self.rest = None;
        let is_own = is_new || self.waiting.front().is_some_and(|task| task.next <= i);
        self.note_ends(self.has_own as usize, now);
        self.has_own = false;
        let is_full = is_own && !self.are_small(now) && !self.has_room(now);
        (self.has_own, self.new) = (is_own, self.new + is_own as u32);
        self.waiting.retain_mut(|task| {
            task.next = task.next.max(i + 1);
            task.next < task.end
        });
        let next = self.waiting.front().map_or(self.end, |task| task.next);
        let far = match self.each(now) {
            0 => Some(usize::MAX),
            each => (each >= LARGE).then(|| next.saturating_sub(i) as usize * each),
        };
        Passed { far, is_full }
    }

    /// The next collection is for a heap with so many bytes. There was one just now.
    pub fn set_goal(&mut self, goal: usize, now: Bytes) {
        (self.goal, self.base, self.new) = (goal, now.heap, self.running.count() + self.has_own as u32);
    }

    /// See `Limits`.
    pub fn show(&self, limits: &Limits, now: Bytes) {
        let each = self.measured(now).max(self.large);
        let (mut much, mut little) = (0, 0);
        if self.is_helped && (self.running.count() > 0 || !self.waiting.is_empty() && !self.are_small(now)) {
            much = self.most_bytes(room_to_end(), each, 6);
            if self.running.count() == 0 {
                // The main thread has started its own one below the goal.
                little = much.min(self.goal.saturating_add(each));
            }
        }
        limits.has_running.store(self.running.count() > 0, Ordering::Relaxed);
        limits.are_large.store(self.end != 0 && !self.are_small(now), Ordering::Relaxed);
        limits.oldest.store(self.running.0.front().copied().unwrap_or(usize::MAX), Ordering::Relaxed);
        limits.base.store(self.base, Ordering::Relaxed);
        limits.if_much.store(much, Ordering::Relaxed);
        limits.if_little.store(little, Ordering::Relaxed);
    }

    pub fn is_open(&self) -> bool {
        self.end != 0 || self.running.count() != 0
    }

    pub fn retain(&mut self, keep: impl FnMut(&mut Task) -> bool) {
        self.waiting.retain_mut(keep);
    }
}

/// A collection waits for the end of a result until the heap has so many bytes. 0: it does not wait. All threads read this without
/// a lock. What they see can be old or a mixture, and then a collection only comes too soon or too late.
pub(super) struct Limits {
    /// A helper has a result.
    has_running: AtomicBool,
    are_large: AtomicBool,
    /// The limits, if a collection would lose much work of the helpers, and if it would not.
    if_much: AtomicUsize,
    if_little: AtomicUsize,
    base: AtomicUsize,
    /// `Bytes::made` at the start of the oldest one that a helper has.
    oldest: AtomicUsize,
}

impl Limits {
    pub const fn new() -> Limits {
        Limits {
            has_running: AtomicBool::new(false),
            are_large: AtomicBool::new(false),
            if_much: AtomicUsize::new(0),
            if_little: AtomicUsize::new(0),
            base: AtomicUsize::new(0),
            oldest: AtomicUsize::new(usize::MAX),
        }
    }

    /// How large the heap can become before the next collection because of results. 0: not larger than its goal.
    pub fn most_bytes(&self) -> usize {
        self.if_much.load(Ordering::Relaxed)
    }

    /// The main thread evaluates results that are large, or nobody knows it yet.
    pub fn are_large(&self) -> bool {
        self.are_large.load(Ordering::Relaxed)
    }

    pub fn has_running(&self) -> bool {
        self.has_running.load(Ordering::Relaxed)
    }

    pub fn may_wait(&self, now: Bytes) -> bool {
        let new = now.heap.saturating_sub(self.base.load(Ordering::Relaxed));
        // In a question of the host, the main thread can have passed a result that a helper still evaluates.
        let is_old = now.made.saturating_sub(self.oldest.load(Ordering::Relaxed)) >= 4 * LARGE;
        let is_much = is_old || now.far >= LARGE.max(new / 8);
        now.heap <= if is_much { &self.if_much } else { &self.if_little }.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::schedule::How;
    use super::*;
    use crate::word::EMPTY_LIST;

    const MB: usize = 1 << 20;

    fn opened(count: u32, width: u32) -> Results {
        let mut results = Results::new();
        results.set_goal(512 * MB, at(0));
        assert!(results.open(Task::new(How::Json, EMPTY_LIST, 1..count), width, at(0)));
        results
    }

    /// Without a collection.
    fn at(mb: usize) -> Bytes {
        Bytes { made: mb * MB, heap: mb * MB, far: mb * MB }
    }

    /// Starts a large one.
    fn start(results: &mut Results, now: Bytes) -> Option<Task> {
        results.start(now).inspect(|task| assert!(task.is_far && task.next + 1 == task.end))
    }

    fn passed(far: Option<usize>, is_full: bool) -> Passed {
        Passed { far, is_full }
    }

    #[test]
    fn large_results_start_in_order_and_with_a_limit() {
        for (width, most) in [(2, 1), (3, 1), (4, 1), (8, 3), (16, 3)] {
            let mut results = opened(16, width);
            for i in 1..=most {
                assert_eq!(start(&mut results, at(0)).map(|task| task.next), Some(i), "{width} threads");
            }
            assert!(results.start(at(0)).is_none(), "{width} threads");
        }
    }

    #[test]
    fn no_result_starts_without_room() {
        let mut results = opened(16, 8);
        let task = start(&mut results, at(0)).expect("a task");
        // One has ended, and the main thread has one half of its own.
        results.end(&task, 1, 220 * MB, at(330));
        assert_eq!(results.each(at(330)), 220 * MB);
        assert!(results.start(at(330)).is_none());
        let after = Bytes { made: 330 * MB, heap: 10 * MB, far: 0 };
        results.set_goal(256 * MB, after);
        assert_eq!(start(&mut results, after).map(|task| task.next), Some(2));
    }

    #[test]
    fn small_results_are_an_ordinary_task() {
        let mut results = opened(100, 8);
        let first = start(&mut results, at(0)).expect("a task");
        assert!(!results.are_first(at(9)), "nobody knows yet");
        results.end(&first, 1, 8 * MB, at(16));
        assert!(results.are_first(at(16)));
        let rest = results.start(at(16)).expect("a task");
        assert_eq!((rest.next, rest.end, rest.is_far), (2, 100, false));
        results.give_back(Task { next: 6, ..rest });
        assert_eq!(results.pass(1, false, at(16)), passed(None, false));
        assert_eq!(results.start(at(16)).map(|task| task.next), Some(6));
    }

    #[test]
    fn a_small_result_can_be_a_large_one() {
        let mut results = opened(100, 8);
        let first = start(&mut results, at(0)).expect("a task");
        results.end(&first, 1, MB, at(2));
        let mut task = results.start(at(2)).expect("a task");
        results.give_back(Task { next: 6, ..task });
        assert!(results.grow(LARGE, at(40)));
        assert!(!results.are_first(at(40)));
        task.is_far = true;
        results.end(&task, 1, 150 * MB, at(160));
        assert_eq!((results.running.count(), results.large), (0, 150 * MB));
        // There is no room for a second one.
        results.start(at(160)).expect("a task");
        assert!(!results.grow(LARGE, at(500)));
        // So many small ones later, the next ones are small again.
        results.note_ends(LAST, at(500));
        assert_eq!(results.each(at(501)), MB / 8);
    }

    #[test]
    fn what_was_stopped_goes_back_to_its_place_and_needs_more() {
        let mut results = opened(16, 8);
        let tasks: Vec<_> = (0..3).filter_map(|_| start(&mut results, at(0))).collect();
        for task in [&tasks[1], &tasks[0]] {
            results.note_lost(task, at(400));
            results.give_back(Task { stops: 1, ..*task });
            results.end(task, 0, 0, at(400));
        }
        assert_eq!(results.waiting.iter().map(|task| task.next).collect::<Vec<_>>(), [1, 2, 4]);
        assert_eq!(results.each(at(400)), 100 * MB);
        results.note_lost(&Task { stops: 2, ..tasks[2] }, at(400));
        assert_eq!(results.each(at(400)), 200 * MB);
    }

    #[test]
    fn two_threads_end_the_trials_if_all_fail() {
        for (width, ends, trials) in [(2, false, 2), (2, true, 8), (4, false, 8)] {
            let mut results = opened(16, width);
            let starts = (1..=8).filter(|&i| {
                let now = Bytes { made: if ends { i * 100 * MB } else { 100 * MB }, heap: 10 * MB, far: 0 };
                results.set_goal(512 * MB, now);
                let Some(task) = start(&mut results, now) else { return false };
                if !ends {
                    results.rest();
                }
                results.end(&task, ends as usize, 90 * MB, now);
                results.pass(task.next, false, now);
                true
            });
            assert_eq!(starts.count(), trials, "{width} threads");
        }
    }

    #[test]
    fn after_a_trial_that_fails_nobody_starts_for_some_time() {
        let mut results = opened(16, 8);
        let task = start(&mut results, at(0)).expect("a task");
        results.rest();
        results.end(&task, 0, 0, at(1));
        assert!(!results.may_start(at(1)));
        let (first, rest) = results.rest.expect("a rest");
        results.rest = Some((first - rest, rest));
        let task = start(&mut results, at(1)).expect("one trial");
        assert!(!results.may_start(at(1)), "only one at a time");
        results.rest();
        assert_eq!(results.rest.map(|(_, rest)| rest), Some(2 * FIRST_REST));
        results.pass(1, false, at(1));
        assert!(results.rest.is_none(), "the main thread has asked for all that the first one needs");
        results.rest();
        results.end(&task, 1, 0, at(1));
        assert!(results.rest.is_none());
    }

    #[test]
    fn the_main_thread_passes_what_it_evaluates_itself() {
        let mut results = opened(16, 8);
        assert_eq!(results.pass(0, true, at(0)), passed(None, false));
        let task = start(&mut results, at(0)).expect("a task");
        assert_eq!(results.pass(1, false, at(150)), passed(Some(100 * MB), false));
        assert!(!results.has_own);
        results.end(&task, 1, 150 * MB, at(300));
        // The next one is its own, and there is room for it.
        assert_eq!(results.pass(2, true, at(300)), passed(Some(120 * MB), false));
        assert!(results.has_own);
        assert_eq!(results.pass(3, true, at(700)), passed(Some(200 * MB), true));
        assert_eq!(results.waiting.front().map(|task| task.next), Some(4));
        assert_eq!(results.pass(15, false, at(900)).far, Some(200 * MB));
        assert!(results.waiting.is_empty());
        results.close();
        assert!(!results.is_open());
        assert_eq!(results.pass(16, true, at(900)), passed(None, false));
    }

    #[test]
    fn a_collection_waits_for_results_and_not_too_long() {
        let (mut results, limits) = (opened(16, 8), Limits::new());
        results.set_goal(256 * MB, at(10));
        let task = start(&mut results, at(10)).expect("a task");
        results.show(&limits, at(10));
        assert!(limits.has_running() && limits.may_wait(at(800)) && !limits.may_wait(at(801)));
        assert!(limits.may_wait(Bytes { far: 0, ..at(300) }), "a helper has done much");
        let near = Bytes { far: 0, ..at(100) };
        assert!(!limits.may_wait(near), "nothing of the helpers would be lost");
        results.end(&task, 1, 100 * MB, at(210));
        results.close();
        results.show(&limits, at(210));
        assert!(!limits.has_running() && limits.most_bytes() == 0 && !limits.may_wait(at(210)));
    }
}
