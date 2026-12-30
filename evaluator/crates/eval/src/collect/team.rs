//! Several threads that do one step of a collection together. The evaluator does not run, and its helpers sleep.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::Builder;

use native::near::Processors;

use super::MIB;
use crate::par;
use crate::vm::Vm;

/// How many threads a collection may use, and where they run.
#[derive(Clone, Copy)]
pub(super) struct Crew {
    pub count: usize,
    pub near: Option<Processors>,
}

impl Crew {
    /// Calls `work` on this thread and on up to `count - 1` others. If the system gives fewer threads, the others do more.
    pub fn together(&self, work: impl Fn() + Sync) {
        std::thread::scope(|scope| {
            for _ in 1..self.count {
                let started = Builder::new().spawn_scoped(scope, || {
                    if let Some(near) = &self.near {
                        near.stay();
                    }
                    work();
                });
                if started.is_err() {
                    break;
                }
            }
            work();
        });
    }

    /// Calls `work` for the numbers below `count`, in any order. A larger number starts after all smaller ones.
    pub fn each(&self, count: usize, work: impl Fn(usize) + Sync) {
        if self.count == 1 {
            return (0..count).for_each(work);
        }
        let next = AtomicUsize::new(0);
        self.together(|| {
            loop {
                let number = next.fetch_add(1, Ordering::Relaxed);
                if number >= count {
                    return;
                }
                work(number);
            }
        });
    }
}

impl Vm {
    /// Who collects so many bytes. A new thread costs as much as the marks for some MiB.
    pub(super) fn crew(&self, bytes: usize) -> Crew {
        const LEAST: usize = 32 * MIB;
        // Most collections in a test are small, so some of them have more threads for no reason.
        let is_test = self.options.collect_stress != 0 && self.collector.count.is_multiple_of(4);
        let is_large = bytes >= LEAST || is_test;
        // The evaluator has the threads already, but they sleep.
        let count = if par::is_on() && is_large { self.par.team.width() as usize } else { 1 };
        Crew { count, near: self.par.near }
    }
}

/// Results that several threads write.
struct Places<T>(*mut T);

// SAFETY: see `Crew::collect`.
unsafe impl<T: Send> Sync for Places<T> {}

impl Crew {
    /// The results of `work` for the numbers below `count`.
    pub fn collect<T: Copy + Default + Send>(&self, count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
        let mut results = vec![T::default(); count];
        let places = &Places(results.as_mut_ptr());
        // SAFETY: each number comes once.
        self.each(count, |number| unsafe { places.0.add(number).write(work(number)) });
        results
    }
}

/// The work of several threads that ends when none of them has any.
pub(super) struct Pool<T> {
    /// How many threads wait, without the parts that wait for them.
    hungry: AtomicIsize,
    waiting_parts: AtomicUsize,
    is_over: AtomicBool,
    state: Mutex<State<T>>,
}

struct State<T> {
    parts: Vec<T>,
    active: usize,
}

impl<T> Pool<T> {
    pub fn new(first: T) -> Pool<T> {
        Pool {
            hungry: AtomicIsize::new(-1),
            waiting_parts: AtomicUsize::new(1),
            is_over: AtomicBool::new(false),
            state: Mutex::new(State { parts: vec![first], active: 0 }),
        }
    }

    fn change<U>(&self, change: impl FnOnce(&mut State<T>) -> U) -> U {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let result = change(&mut state);
        self.waiting_parts.store(state.parts.len(), Ordering::Relaxed);
        result
    }

    /// Before the first `take` of a thread. False if the others have done all.
    pub fn enter(&self) -> bool {
        self.change(|state| {
            let is_open = !self.is_over.load(Ordering::Relaxed);
            state.active += is_open as usize;
            is_open
        })
    }

    #[inline(always)]
    pub fn is_hungry(&self) -> bool {
        self.hungry.load(Ordering::Relaxed) > 0
    }

    pub fn give(&self, part: T) {
        self.change(|state| {
            self.hungry.fetch_sub(1, Ordering::Relaxed);
            state.parts.push(part);
        });
    }

    /// The next work of a thread that has none. `None`: nobody has any.
    pub fn take(&self) -> Option<T> {
        let first = self.change(|state| {
            self.hungry.fetch_add(1, Ordering::Relaxed);
            let part = state.parts.pop();
            if part.is_none() {
                state.active -= 1;
                if state.active == 0 {
                    self.is_over.store(true, Ordering::Relaxed);
                }
            }
            part
        });
        if first.is_some() {
            return first;
        }
        loop {
            par::wait_until(|| self.waiting_parts.load(Ordering::Relaxed) != 0 || self.is_over.load(Ordering::Relaxed));
            if self.is_over.load(Ordering::Relaxed) {
                return None;
            }
            let part = self.change(|state| {
                let part = state.parts.pop();
                state.active += part.is_some() as usize;
                part
            });
            if part.is_some() {
                return part;
            }
        }
    }
}

/// Which of the first jobs of a list are done.
pub(super) struct Done {
    jobs: Vec<AtomicBool>,
    /// All jobs below this number are done.
    first_open: AtomicUsize,
}

impl Done {
    pub fn new(count: usize) -> Done {
        Done { jobs: (0..count).map(|_| AtomicBool::new(false)).collect(), first_open: AtomicUsize::new(0) }
    }

    /// Whether all jobs below `count` are done. What they wrote is visible then.
    pub fn is_done(&self, count: usize) -> bool {
        self.first_open.load(Ordering::SeqCst) >= count
    }

    pub fn end(&self, job: usize) {
        self.jobs[job].store(true, Ordering::SeqCst);
        loop {
            let first = self.first_open.load(Ordering::SeqCst);
            if !self.jobs.get(first).is_some_and(|job| job.load(Ordering::SeqCst)) {
                return;
            }
            // If this fails, another thread has moved it.
            let _ = self.first_open.compare_exchange(first, first + 1, Ordering::SeqCst, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// Each part is a number, and its work is all smaller numbers.
    #[test]
    fn a_pool_ends_when_all_work_is_done() {
        let crew = Crew { count: 4, near: None };
        let (rounds, first) = if cfg!(miri) { (1, 6) } else { (200, 12) };
        for _ in 0..rounds {
            let (pool, sum) = (Pool::new(vec![first]), AtomicU64::new(0));
            crew.together(|| {
                if !pool.enter() {
                    return;
                }
                while let Some(mut open) = pool.take() {
                    while let Some(number) = open.pop() {
                        sum.fetch_add(1, Ordering::Relaxed);
                        open.extend(0..number);
                        if pool.is_hungry() && open.len() > 1 {
                            pool.give(open.split_off(open.len() / 2));
                        }
                    }
                }
            });
            assert_eq!(sum.load(Ordering::Relaxed), 1 << first);
        }
    }

    #[test]
    fn jobs_wait_for_those_before_them() {
        let (done, last) = (Done::new(100), AtomicU64::new(0));
        Crew { count: 4, near: None }.each(100, |job| {
            par::wait_until(|| done.is_done(job));
            assert_eq!(last.swap(job as u64 + 1, Ordering::Relaxed), job as u64);
            done.end(job);
        });
        assert!(done.is_done(100));
    }

    /// Each of the two sees that the other one is ready, or both leave the last step to the other.
    #[test]
    fn jobs_that_end_together_are_done() {
        for _ in 0..if cfg!(miri) { 12 } else { 2000 } {
            let (done, started) = (Done::new(2), AtomicU64::new(0));
            let end = |job| {
                started.fetch_add(1, Ordering::Relaxed);
                while started.load(Ordering::Relaxed) != 2 {
                    std::hint::spin_loop();
                }
                done.end(job);
            };
            std::thread::scope(|scope| {
                scope.spawn(|| end(1));
                end(0);
            });
            assert!(done.is_done(2));
        }
    }
}

#[cfg(all(test, not(miri)))]
mod real {
    use super::*;
    use crate::par::wait_until;
    use std::sync::atomic::AtomicU32;

    const ROUNDS: usize = 100_000;

    struct Data(Vec<u32>);
    // SAFETY: a job writes its place before its end, and others read it after that.
    unsafe impl Sync for Data {}

    /// Both jobs end at the same time, and a third thread reads what they wrote.
    #[test]
    fn jobs_that_end_together() {
        let all: Vec<Done> = (0..ROUNDS).map(|_| Done::new(2)).collect();
        let (data, turn, ready) = (Data(vec![0; ROUNDS * 64]), AtomicU32::new(0), AtomicU32::new(0));
        let place = |round: usize, job: usize| (&raw const data.0[round * 64 + job * 32]).cast_mut();
        let lost = AtomicU32::new(0);
        std::thread::scope(|scope| {
            for job in 0..2 {
                let (all, turn, ready, place) = (&all, &turn, &ready, &place);
                scope.spawn(move || {
                    for (round, done) in all.iter().enumerate() {
                        wait_until(|| turn.load(Ordering::SeqCst) == round as u32 + 1);
                        unsafe { place(round, job).write_volatile(1) };
                        done.end(job);
                        ready.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
            for (round, done) in all.iter().enumerate() {
                turn.store(round as u32 + 1, Ordering::SeqCst);
                while !done.is_done(2) {
                    if ready.load(Ordering::SeqCst) == 2 * (round as u32 + 1) && !done.is_done(2) {
                        lost.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                }
                if done.is_done(2) {
                    assert_eq!([0, 1].map(|job| unsafe { place(round, job).read_volatile() }), [1; 2]);
                }
                wait_until(|| ready.load(Ordering::SeqCst) == 2 * (round as u32 + 1));
            }
        });
        assert_eq!(lost.into_inner(), 0, "a last step that nobody made");
    }
}
