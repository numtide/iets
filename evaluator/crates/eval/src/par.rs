//! Several threads that evaluate on one heap: what they share, and how they read and write it.
//!
//! Each thread has a `Vm` of its own, with its own stacks and its own part of the heap. The tables that give numbers to names,
//! shapes, contexts and code are shared. A writer has the lock of the table. A reader needs none: it gets the number of an
//! entry from another thread only after that thread has written the entry.
//!
//! A thread claims a thunk before it runs it: the state word of a busy thunk has the number of its thread. Thread 0 is the
//! main thread. It does what a sequential evaluation does, in the same order, and it alone writes errors to thunks and
//! texts to the terminal. The helpers force cells that the main thread needs later. A helper that cannot go on gives its
//! thunks back as they were.
//!
//! `schedule.rs` says which threads run. `team.rs` has what a `Vm` does as one of them.

use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use crate::heap::state;
use crate::vm::Vm;
use crate::word::*;

pub mod costs;
mod results;
mod schedule;
pub(crate) use results::{LARGE, room_to_end};
pub use schedule::*;

/// The main thread, those that run, and those that wait for a thunk of another one.
pub const MAX_THREADS: usize = 64;

/// The number of the thread in the state word of a busy thunk.
pub const OWNER_SHIFT: u32 = 24;
const OWNER_MASK: u32 = (MAX_THREADS as u32 - 1) << OWNER_SHIFT;
/// In the state word of a busy thunk: another thread waits for it.
pub const WAITED: u32 = 1 << 30;
/// The owner takes the place of the high bits of a body number.
pub const MAX_BODIES: u32 = 1 << (OWNER_SHIFT - 2);

#[inline(always)]
pub fn owner_of(state: u32) -> u32 {
    (state & OWNER_MASK) >> OWNER_SHIFT
}

#[inline(always)]
pub fn is_busy(state: u32) -> bool {
    state & 3 == state::BUSY && state != state::FAILED
}

/// The number of arguments in the state word of an application, which can run now.
#[inline(always)]
pub fn argument_count(state: u32) -> u32 {
    (state & ((1 << OWNER_SHIFT) - 1)) >> 2
}

/// The state of a busy thunk before its claim.
pub fn unclaimed(busy: u32) -> u32 {
    let state = busy & !(OWNER_MASK | WAITED);
    if state & state::BUSY_APPLY == 0 {
        state ^ (state::CODE ^ state::BUSY)
    } else {
        state & !state::BUSY_APPLY ^ (state::APPLY ^ state::BUSY)
    }
}

/// A place for one writer at a time, which its users arrange.
pub(crate) struct Global<T>(UnsafeCell<T>);

unsafe impl<T> Sync for Global<T> {}

impl<T> Global<T> {
    pub const fn new(value: T) -> Global<T> {
        Global(UnsafeCell::new(value))
    }

    #[inline(always)]
    pub fn at(&self) -> *mut T {
        self.0.get()
    }
}

/// It changes only while no helper runs.
static MODE: Global<Mode> = Global::new(Mode::One);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    One,
    Many,
    /// One thread, on a heap with values of helpers.
    OneAfterMany,
}

/// Whether more than one thread can run now.
#[inline(always)]
pub fn is_on() -> bool {
    unsafe { *MODE.at() == Mode::Many }
}

/// Whether a value can be `EARLY`.
#[inline(always)]
pub(crate) fn has_early() -> bool {
    unsafe { *MODE.at() != Mode::One }
}

/// Whether a helper has a handle of a shared table. Before that, the main thread needs no lock.
static HAS_HELPERS: AtomicBool = AtomicBool::new(false);

/// Whether a helper has evaluated something since `start_alone`.
static HAD_HELPERS: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub fn had_helpers() -> bool {
    HAD_HELPERS.load(Ordering::Relaxed)
}

/// For a new evaluator.
pub fn start_alone() {
    HAD_HELPERS.store(false, Ordering::Relaxed);
}

/// Whether the main thread has started a helper. Until then, it does all as a sequential evaluation does.
pub fn has_helpers() -> bool {
    HAS_HELPERS.load(Ordering::Relaxed)
}

fn set_on(is_on: bool) {
    HAS_HELPERS.store(false, Ordering::Relaxed);
    let mode = match (is_on, had_helpers()) {
        (true, _) => Mode::Many,
        (false, true) => Mode::OneAfterMany,
        (false, false) => Mode::One,
    };
    unsafe { *MODE.at() = mode }
}

/// While all helpers sleep, the main thread can write to shared tables without their locks. Returns what to give to the next
/// call, after which the locks are necessary again.
pub(crate) fn need_locks(are_needed: bool) -> bool {
    HAS_HELPERS.swap(are_needed, Ordering::Relaxed)
}

// A word that another thread can write is read one time, with one of these functions. The compiler can load a plain one again,
// and get another value then.

/// What the writer wrote before this word is visible after the read.
///
/// # Safety
/// `p` is the address of an aligned word of the heap or of a table.
#[inline(always)]
pub unsafe fn read(p: *const u32) -> u32 {
    unsafe { (*(p as *const AtomicU32)).load(Ordering::Acquire) }
}

/// Two words at once, the first one in the low half.
///
/// # Safety
/// As for `read`, with an address that is a multiple of 8.
#[inline(always)]
pub unsafe fn read_both(p: *const u32) -> u64 {
    unsafe { (*(p as *const AtomicU64)).load(Ordering::Acquire) }
}

/// Writes after all writes before it.
///
/// # Safety
/// As for `read`.
#[inline(always)]
pub unsafe fn publish(p: *mut u32, word: u32) {
    unsafe { (*(p as *const AtomicU32)).store(word, Ordering::Release) }
}

/// The address of a table that another thread can put there.
///
/// # Safety
/// As for `read_both`.
#[inline(always)]
pub unsafe fn read_address<T>(p: *const *mut T) -> *mut T {
    unsafe { (*(p as *const AtomicPtr<T>)).load(Ordering::Acquire) }
}

/// # Safety
/// As for `read_both`.
#[inline(always)]
pub unsafe fn publish_address<T>(p: *mut *mut T, address: *mut T) {
    unsafe { (*(p as *const AtomicPtr<T>)).store(address, Ordering::Release) }
}

/// # Safety
/// As for `read_both`.
#[inline(always)]
pub unsafe fn publish_both(p: *mut u32, words: u64) {
    unsafe { (*(p as *const AtomicU64)).store(words, Ordering::Release) }
}

/// Writes two words, and gives the old ones.
///
/// # Safety
/// As for `read_both`.
#[inline(always)]
pub unsafe fn swap_both(p: *mut u32, words: u64) -> u64 {
    unsafe { (*(p as *const AtomicU64)).swap(words, Ordering::SeqCst) }
}

/// Writes two words if the old ones are still there.
///
/// # Safety
/// As for `read_both`.
#[inline(always)]
pub unsafe fn change_both(p: *mut u32, old: u64, new: u64) -> bool {
    unsafe { (*(p as *const AtomicU64)).compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_ok() }
}

/// Fills a slot that is a `HOLE`. The result is what the slot has then.
///
/// # Safety
/// As for `read`.
#[inline(always)]
pub unsafe fn fill(p: *mut u32, cell: Word) -> Word {
    unsafe { replace(p, HOLE, cell) }
}

/// Writes a word that gets its value one time, if it still has the value from its start. The result is what it has then.
///
/// # Safety
/// As for `read`.
#[inline(always)]
pub unsafe fn replace(p: *mut u32, start: Word, word: Word) -> Word {
    if !is_on() {
        unsafe { *p = word };
        return word;
    }
    let place = unsafe { &*(p as *const AtomicU32) };
    // An exchange that fails is no write, but ThreadSanitizer takes it for one. If two threads fill a slot at the same time, it
    // can still report a race with a plain read after that.
    let now = place.load(Ordering::Acquire);
    if now != start {
        return now;
    }
    place.compare_exchange(start, word, Ordering::SeqCst, Ordering::SeqCst).map_or_else(|other| other, |_| word)
}

/// Ends the work of all helpers. After this, each of them sleeps, the queue is empty, no lock is held, and no thunk belongs to
/// a helper. The next task wakes them again. Only the main thread calls it. It runs a thunk then if a function of the host asked
/// something that failed. This is the only way to stop the helpers.
pub fn wait_idle(vm: &mut Vm) {
    debug_assert!(!vm.is_helper() && holds_no_lock());
    vm.par.team.wait_idle(schedule::MOST_AWAY);
    vm.take_thunks();
}

/// How many different locks a thread can have at the same time.
const MOST_LOCKS: usize = 8;

thread_local! {
    /// How many locks this thread has, and which ones, with those that it has several times.
    static LOCKS: Cell<u32> = const { Cell::new(0) };
    static HELD: Cell<[*const Lock; MOST_LOCKS]> = const { Cell::new([std::ptr::null(); MOST_LOCKS]) };
}

/// Whether this thread has no lock now. Nobody waits for a thunk with one.
pub fn holds_no_lock() -> bool {
    LOCKS.get() == 0
}

/// For a helper that never goes on: the others get all its locks. A table that is full ends before it changes something.
pub(crate) fn leave_locks() {
    for lock in HELD.get() {
        // SAFETY: the tables live longer than the helpers.
        if let Some(lock) = unsafe { lock.as_ref() } {
            lock.depth.store(0, Ordering::Relaxed);
            lock.owner.store(0, Ordering::Release);
        }
    }
}

/// Waits for something that another thread does soon, and that needs no thunk of this one.
pub(crate) fn wait_until(is_done: impl Fn() -> bool) {
    let mut tries = 0u32;
    while !is_done() {
        tries = tries.wrapping_add(1);
        if tries.is_multiple_of(128) {
            native::host::while_waiting();
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Repeats a search that gave this place for a new entry, now with the lock: another thread can have added the entry.
#[inline(always)]
pub(crate) fn look_again<T, P>(place: P, look: impl FnOnce() -> Result<T, P>) -> Result<T, P> {
    if is_on() { look() } else { Err(place) }
}

/// A table that all threads use. This is the handle of one thread.
///
/// `Deref` is for reads of entries that are complete. With more than one thread, `DerefMut` needs the lock.
pub struct Shared<T> {
    at: *mut Inner<T>,
    /// The thread. The handle of the main thread frees the table, after the end of the helpers.
    me: u32,
}

struct Inner<T> {
    table: T,
    lock: Lock,
    /// Whether a helper has a handle. Only a debug build reads it.
    has_helper: AtomicBool,
}

// SAFETY: the rules above.
unsafe impl<T> Send for Shared<T> {}

impl<T> Shared<T> {
    pub fn new(table: T) -> Shared<T> {
        let inner = Inner { table, lock: Lock::new(), has_helper: AtomicBool::new(false) };
        Shared { at: Box::into_raw(Box::new(inner)), me: 0 }
    }

    /// The handle of a helper thread.
    pub fn again(&self, helper: u32) -> Shared<T> {
        HAS_HELPERS.store(true, Ordering::Relaxed);
        HAD_HELPERS.store(true, Ordering::Relaxed);
        unsafe { (*self.at).has_helper.store(true, Ordering::Relaxed) };
        Shared { at: self.at, me: helper }
    }

    /// The thread can have this lock already. Nobody evaluates anything while he has one.
    #[inline(always)]
    pub fn lock(&self) -> Guard {
        if !is_on() {
            return Guard(None);
        }
        let lock = unsafe { &(*self.at).lock };
        lock.lock(self.me);
        Guard(Some(lock))
    }

    /// The lock, if no thread has it now.
    pub fn try_lock(&self) -> Option<Guard> {
        if !is_on() {
            return Some(Guard(None));
        }
        let lock = unsafe { &(*self.at).lock };
        lock.try_lock(self.me).then(|| Guard(Some(lock)))
    }

    pub fn is_locked_here(&self) -> bool {
        unsafe { (*self.at).lock.is_of(self.me) }
    }
}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        if self.me == 0 {
            drop(unsafe { Box::from_raw(self.at) });
        }
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        unsafe { &(*self.at).table }
    }
}

impl<T> DerefMut for Shared<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // In a unit test, the helpers can be those of another evaluator.
        let has_helper = || has_helpers() && unsafe { (*self.at).has_helper.load(Ordering::Relaxed) };
        debug_assert!(!has_helper() || self.is_locked_here(), "a write without the lock");
        unsafe { &mut (*self.at).table }
    }
}

/// A table in parts that have a lock each, for work that is too long for a lock of all threads. The owner of a part evaluates
/// nothing.
pub(crate) struct Parts<T> {
    parts: Box<[Part<T>; PARTS]>,
}

struct Part<T> {
    lock: Lock,
    table: UnsafeCell<T>,
}

const PARTS: usize = 64;

// SAFETY: only the owner of its lock uses a part, or the one thread that there is.
unsafe impl<T: Send> Sync for Parts<T> {}

impl<T: Default> Parts<T> {
    pub fn new() -> Parts<T> {
        let part = |_| Part { lock: Lock::new(), table: UnsafeCell::new(T::default()) };
        Parts { parts: Box::new(std::array::from_fn(part)) }
    }

    /// Runs `work` with the part for a key. `me` = the thread, which has none of the parts.
    pub fn with<R>(&self, me: u32, key: u32, work: impl FnOnce(&mut T) -> R) -> R {
        let part = &self.parts[key as usize % PARTS];
        let _lock = Guard(is_on().then(|| {
            part.lock.lock(me);
            &raw const part.lock
        }));
        // SAFETY: see above.
        work(unsafe { &mut *part.table.get() })
    }
}

/// A lock for some lines of code.
#[repr(align(64))]
struct Lock {
    /// The number of the thread and 1, or 0.
    owner: AtomicU32,
    /// How often its owner has it, without the first time.
    depth: AtomicU32,
}

/// Gives the lock back at the end of a block.
pub struct Guard(Option<*const Lock>);

impl Lock {
    const fn new() -> Lock {
        Lock { owner: AtomicU32::new(0), depth: AtomicU32::new(0) }
    }

    /// A call, so that a program with one thread has only the test of `is_on` in each place.
    #[inline(never)]
    fn lock(&self, me: u32) {
        LOCKS.set(LOCKS.get() + 1);
        if self.is_of(me) {
            self.depth.store(self.depth.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
            return;
        }
        while self.owner.compare_exchange(0, me + 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            wait_until(|| self.owner.load(Ordering::Relaxed) == 0);
        }
        self.keep_place(std::ptr::null(), self);
    }

    /// For `leave_locks`.
    fn keep_place(&self, before: *const Lock, after: *const Lock) {
        HELD.with(|held| {
            let held = held.as_ptr() as *mut *const Lock;
            // SAFETY: the places of this thread.
            let place = (0..MOST_LOCKS).map(|i| unsafe { &mut *held.add(i) }).find(|place| **place == before);
            *place.expect("a place for a lock") = after;
        });
    }

    fn try_lock(&self, me: u32) -> bool {
        let is_free = || self.owner.load(Ordering::Relaxed) == 0;
        let take = || self.owner.compare_exchange(0, me + 1, Ordering::SeqCst, Ordering::SeqCst);
        let is_mine = is_free() && take().is_ok();
        if is_mine {
            LOCKS.set(LOCKS.get() + 1);
            self.keep_place(std::ptr::null(), self);
        }
        is_mine
    }

    fn is_of(&self, me: u32) -> bool {
        self.owner.load(Ordering::Relaxed) == me + 1
    }

    #[inline(never)]
    fn unlock(&self) {
        LOCKS.set(LOCKS.get() - 1);
        let depth = self.depth.load(Ordering::Relaxed);
        if depth == 0 {
            self.keep_place(self, std::ptr::null());
            self.owner.store(0, Ordering::Release);
        } else {
            self.depth.store(depth - 1, Ordering::Relaxed);
        }
    }
}

impl Drop for Guard {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(lock) = self.0 {
            // SAFETY: the table lives longer than the lock of one thread.
            unsafe { (*lock).unlock() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{many, vm_with};
    use crate::vm::Options;

    #[test]
    fn a_claim_keeps_the_state() {
        let owner = (MAX_THREADS as u32 - 1) << OWNER_SHIFT;
        for (state, claimed) in [
            (77 << 2 | state::CODE, 77 << 2 | state::BUSY),
            (3 << 2 | state::APPLY, 3 << 2 | state::BUSY | state::BUSY_APPLY),
        ] {
            for busy in [claimed, claimed | owner, claimed | owner | WAITED] {
                assert!(is_busy(busy));
                assert_eq!(unclaimed(busy), state);
            }
            assert_eq!(owner_of(claimed | owner), MAX_THREADS as u32 - 1);
        }
        assert_eq!(argument_count(3 << 2 | state::BUSY | state::BUSY_APPLY | owner), 3);
    }

    #[test]
    fn the_first_word_stays() {
        let (_lock, _vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let mut slot = HOLE;
        assert_eq!(unsafe { [fill(&mut slot, 8), fill(&mut slot, 16), slot] }, [8, 8, 8]);
    }

    #[test]
    fn one_thread_at_a_time_has_a_lock() {
        const ROUNDS: u64 = if cfg!(miri) { 50 } else { 20_000 };
        let (_lock, _vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let counter = Shared::new(0u64);
        std::thread::scope(|scope| {
            for thread in 1..4 {
                let mut counter = counter.again(thread);
                scope.spawn(move || {
                    for _ in 0..ROUNDS {
                        let _lock = (counter.lock(), counter.lock());
                        assert!(counter.is_locked_here() && !holds_no_lock());
                        *counter += 1;
                    }
                    assert!(holds_no_lock());
                });
            }
        });
        assert_eq!(*counter, 3 * ROUNDS);
    }
}
