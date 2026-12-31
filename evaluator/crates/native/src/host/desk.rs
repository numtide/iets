//! The desk between Nix and the evaluator: one side works while the other one waits. Both are on the asking thread, but the
//! evaluator has a large stack of its own, so its end is only the end of this stack. The interface is `eval_core.h`.
//!
//! Two threads would need some microseconds for each question, and much more if other programs use the processors.
//!
//! Nothing here can panic outside of `on_this_thread`: such a panic would wait for ever.

use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::Ordering::{Acquire, Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, fence};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread::Thread;
use std::time::Duration;

use super::layout::{
    Attribute, AttributeOf, Core, EC_VERSION, Failure, Functions, Host, Json, JsonFor, Options, Put, PutNumber,
    Question, Ref, Released, Soon, SoonFor, Text, Value, Values,
};
use super::layout::{class, items, state, what};
use super::{context, way_out};
use crate::{fault, futex};

#[derive(Clone, Copy)]
#[repr(u32)]
enum Side {
    Host,
    Core,
}
use Side::{Core as CORE, Host as HOST};

#[derive(Clone, Copy)]
enum Message {
    Ask(Question),
    End,
    /// 0, or the number of an error.
    Answer(u64),
    /// Work for the asking thread.
    Job(Job),
    Done,
}

#[derive(Clone, Copy)]
struct Job {
    run: fn(*mut c_void),
    state: *mut c_void,
}

/// The number of the error for all questions after the end. The evaluator counts its own errors from 2.
const DEAD_NUMBER: u64 = 1;

struct Desk {
    /// Where the stack of each side goes on. Of the side that works, the place is an old one.
    places: [UnsafeCell<*mut c_void>; 2],
    #[cfg(feature = "sanitize")]
    fibers: [UnsafeCell<*mut c_void>; 2],
    message: UnsafeCell<Message>,
}

// SAFETY: only the side that works uses it.
unsafe impl Sync for Desk {}

static DESK: Desk = Desk {
    places: [const { UnsafeCell::new(null_mut()) }; 2],
    #[cfg(feature = "sanitize")]
    fibers: [const { UnsafeCell::new(null_mut()) }; 2],
    message: UnsafeCell::new(Message::Done),
};

impl Desk {
    /// Lets the other side work until it has a message for this one. After that, this side can be on another thread, but only
    /// between two questions. So this is a call: nobody may keep the address of data of the thread over it.
    #[inline(never)]
    fn pass(&self, to: Side, message: Message) -> Message {
        let from = if matches!(to, HOST) { CORE } else { HOST };
        // SAFETY: this side works, and the other one waits in this function or has not started.
        unsafe {
            *self.message.get() = message;
            #[cfg(feature = "sanitize")]
            {
                *self.fibers[from as usize].get() = context::fiber::current();
                context::fiber::switch_to(*self.fibers[to as usize].get(), 0);
            }
            context::switch(self.places[from as usize].get(), *self.places[to as usize].get());
            *self.message.get()
        }
    }
}

static THE_HOST: AtomicPtr<Host> = AtomicPtr::new(null_mut());
/// From the start of `open` to the end of `close`.
static IS_USED: AtomicBool = AtomicBool::new(false);
/// The host has let the evaluator go, and a thread still gives the memory back. One `open` takes this and waits for it.
static IS_ENDING: AtomicBool = AtomicBool::new(false);
/// The stack of the evaluator.
static STACK: Mutex<Option<context::Stack>> = Mutex::new(None);
/// `finish` has started this thread.
static FINISHER: Mutex<Option<Thread>> = Mutex::new(None);
static IS_FINISHED: AtomicU32 = AtomicU32::new(1);
static THE_CORE: OnceLock<&'static Functions> = OnceLock::new();

/// 0, or the class of all errors from now on.
static DEAD: AtomicU32 = AtomicU32::new(0);
/// Threads of the evaluator are left that nobody can end.
static IS_BROKEN: AtomicBool = AtomicBool::new(false);
/// See `is_copy`.
static IS_COPY: AtomicBool = AtomicBool::new(false);
/// How many threads of the evaluator run a function of the host.
static INSIDE: AtomicUsize = AtomicUsize::new(0);
/// Questions that wait for their answer.
static ACTIVE: AtomicU32 = AtomicU32::new(0);

/// Only one thread at a time adds to it.
struct Count(AtomicU64);

impl Count {
    fn add(&self) {
        self.0.store(self.0.load(Relaxed).wrapping_add(1), Relaxed);
    }
}

static ASKED: Count = Count(AtomicU64::new(0));
static CROSSED: Count = Count(AtomicU64::new(0));
static NESTED: Count = Count(AtomicU64::new(0));

fn the_host() -> &'static Host {
    // SAFETY: the host stays until `end`, and no thread of the evaluator is left then.
    unsafe { &*THE_HOST.load(Relaxed) }
}

fn the_core() -> &'static Functions {
    THE_CORE.get().expect("`serve` has set it")
}

// ---- The limits ----

static STOPPED: AtomicBool = AtomicBool::new(false);
static LIMITS: [AtomicPtr<AtomicUsize>; 64] = [const { AtomicPtr::new(null_mut()) }; 64];
/// Who has it knows that the places in `LIMITS` stay.
static LIMITS_LOCK: Mutex<()> = Mutex::new(());

/// Each thread of the evaluator looks at its limit at each call. It changes the limit itself, and can write over this number.
/// So `stop` and `while_waiting` write it again. The number is below all addresses of a stack, also after some thousands of calls.
pub const STOPPED_LIMIT: usize = 1 << 24;

fn lower_limits() {
    if STOPPED.load(SeqCst) {
        let _lock = LIMITS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        LIMITS.iter().for_each(lower);
    }
}

fn lower(limit: &AtomicPtr<AtomicUsize>) {
    // SAFETY: see `watch`.
    if let Some(limit) = unsafe { limit.load(SeqCst).as_ref() } {
        limit.store(STOPPED_LIMIT, SeqCst);
    }
}

/// `stop` makes this limit of a thread very low. Then the thread asks `was_stopped`. The place stays until `unwatch`, and that
/// of thread 0 until the end.
pub fn watch(thread: u32, limit: *mut usize) {
    let _lock = LIMITS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    LIMITS[thread as usize].store(limit.cast(), SeqCst);
}

pub fn unwatch(thread: u32) {
    watch(thread, null_mut());
}

/// Whether the host wants the end of the question that runs now.
#[inline]
pub fn was_stopped() -> bool {
    // A caller that has read the limit of `lower` sees the reason for it, too.
    fence(Acquire);
    STOPPED.load(Relaxed)
}

/// For a thread of the evaluator that waits for another one: after 50 ms, and then again and again. The other one can have ended.
/// The caller has no lock that the host can need.
pub fn while_waiting() {
    if !is_whole() {
        leave();
    }
    lower_limits();
}

// ---- The end of an evaluator that cannot go on ----

/// Why. Atomics, because a handler can write it at any time.
static WHY: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];
static WHY_SIZE: AtomicUsize = AtomicUsize::new(0);

fn set_why(text: &str) {
    let text = text.trim_end_matches('\n').as_bytes();
    WHY.iter().zip(text).for_each(|(place, &byte)| place.store(byte, Relaxed));
    WHY_SIZE.store(text.len().min(WHY.len()), Relaxed);
}

fn why() -> Text {
    // SAFETY: an `AtomicU8` is a byte. The text changes one more time at most, and never gets another place.
    Text::new(unsafe { std::slice::from_raw_parts(WHY.as_ptr().cast(), WHY_SIZE.load(Relaxed)) })
}

thread_local! {
    /// Where the asking thread goes on if the evaluator ends on it, on either stack.
    static WAY_OUT: Cell<*mut c_void> = const { Cell::new(null_mut()) };
    /// Whether this thread is one of `INSIDE`.
    static IS_INSIDE: Cell<bool> = const { Cell::new(false) };
    /// For a helper. See `Seat`.
    static SEAT: Cell<Option<(*const Seat, fn() -> bool)>> = const { Cell::new(None) };
}

/// Whether a helper is in a function of the host. That can last for ever: a pipe can have no writer. The main thread does not
/// have to wait for it.
#[derive(Default)]
pub struct Seat(AtomicU32);

const HERE: u32 = 0;
const AWAY: u32 = 1;
const GONE: u32 = 2;

impl Seat {
    /// This thread has the seat, which stays as long as the thread. `may_leave` says whether it can end in a function of the host
    /// that starts now.
    pub fn sit(&self, may_leave: fn() -> bool) {
        SEAT.set(Some((self, may_leave)));
    }

    /// If the thread is in a function of the host, it sleeps for ever after that, and never uses the heap or its stacks again.
    pub fn take(&self) -> bool {
        self.0.compare_exchange(AWAY, GONE, SeqCst, SeqCst).is_ok()
    }
}

/// The seat of a thread that goes to the host now.
fn leave_seat() -> Option<&'static Seat> {
    let (seat, may_leave) = SEAT.get()?;
    // SAFETY: see `sit`.
    let seat = may_leave().then(|| unsafe { &*seat })?;
    seat.0.store(AWAY, SeqCst);
    Some(seat)
}

/// Whether the seat is still there.
fn is_back(seat: Option<&Seat>) -> bool {
    seat.is_none_or(|seat| seat.0.compare_exchange(AWAY, HERE, SeqCst, SeqCst).is_ok())
}

/// Ends the evaluator. Any thread of it calls this, also in a handler of a signal.
pub(crate) fn on_end(text: &str) -> ! {
    end(text, class::DEAD, |_| {})
}

pub(crate) fn on_end_to_begin_in_order(text: &str) -> ! {
    end(text, super::Other::InOrder as u32, |_| {})
}

/// The same with a line for the user.
pub(crate) fn on_fault(text: &str) -> ! {
    end(text, class::DEAD, fault::report)
}

fn end(text: &str, class: u32, report: fn(&str)) -> ! {
    static HAS_ENDED: AtomicBool = AtomicBool::new(false);
    if !HAS_ENDED.swap(true, SeqCst) {
        report(text);
        set_why(text);
        DEAD.store(class, SeqCst);
        IS_BROKEN.store(true, SeqCst);
        STOPPED.store(true, SeqCst);
        lower_limits();
    }
    // A signal can come in a function of the host. This thread never goes on there, and `close_core` must not wait for it.
    if IS_INSIDE.replace(false) {
        INSIDE.fetch_sub(1, SeqCst);
    }
    fault::unblock();
    leave()
}

/// The thread that asks: a `pthread_t`, or 0 between the questions and in a function of the host.
static ASKER: AtomicUsize = AtomicUsize::new(0);

/// The asking thread can wait for this one, for example at a lock. So this wakes it, after a time in which it did nothing.
fn wake_asker() {
    // The processor time of a thread that did not end.
    #[cfg(target_os = "macos")]
    let used = crate::macos::time_of;
    #[cfg(not(target_os = "macos"))]
    let used = |thread| {
        let mut clock = 0;
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: both only write these places.
        unsafe {
            let is_there = libc::pthread_getcpuclockid(thread, &mut clock) == 0;
            is_there.then(|| {
                libc::clock_gettime(clock, &mut time);
                (time.tv_sec, time.tv_nsec)
            })
        }
    };
    let mut before = None;
    // No question starts any more, but one can be on its way.
    let mut pauses = 5;
    while pauses > 0 {
        // SAFETY: it only waits.
        unsafe { libc::nanosleep(&libc::timespec { tv_sec: 0, tv_nsec: 200_000_000 }, null_mut()) };
        // A thread does not end inside of a question.
        let asker = ASKER.load(SeqCst);
        let Some(now) = (asker != 0).then_some(asker as libc::pthread_t).and_then(used) else {
            pauses -= 1;
            continue;
        };
        if before.replace(now) == Some(now) {
            // SAFETY: see above. `fault::on_fault` knows this signal.
            unsafe { libc::pthread_kill(asker as libc::pthread_t, fault::WAKER) };
        }
    }
}

/// For the handler of `WAKER`: whether it is from `wake_asker`. If the evaluator works on this thread, this is its end. A function of
/// the host can have a lock, so it ends first. See `any`.
pub(crate) fn is_waker(is_own: bool) -> bool {
    if !is_whole() && is_own && !IS_INSIDE.get() && !WAY_OUT.get().is_null() {
        fault::unblock();
        leave();
    }
    !is_whole()
}

/// Goes back to the host. A helper waits for ever.
fn leave() -> ! {
    let place = WAY_OUT.get();
    if place.is_null() {
        wake_asker();
        wait_for_ever()
    }
    #[cfg(feature = "sanitize")]
    // SAFETY: the evaluator has started, so the desk has both.
    unsafe {
        let [host, core] = [HOST, CORE].map(|side| *DESK.fibers[side as usize].get());
        if context::fiber::current() == core {
            context::fiber::switch_to(host, 0);
        }
    }
    // SAFETY: the call runs, because it puts the old place back at its end. What the frames of the evaluator own stays for ever, and
    // nobody uses it.
    unsafe {
        #[cfg(target_os = "macos")]
        fault::leave_handler(place);
        way_out::leave(place)
    }
}

fn wait_for_ever() -> ! {
    loop {
        // SAFETY: it only waits for a signal.
        unsafe { libc::pause() };
    }
}

/// Runs code of the evaluator on the asking thread. None if the evaluator ended there.
pub(super) fn on_this_thread<T, F: FnOnce() -> T>(work: F) -> Option<T> {
    // The stack of the host can be full at each call. That is a fault of the evaluator only while it has a way out.
    extern "C" fn run<T, F: FnOnce() -> T>(state: *mut c_void) {
        let was_own = fault::set_own(true);
        run_work::<T, F>(state);
        fault::set_own(was_own);
    }
    let mut state: (Option<F>, Option<T>) = (Some(work), None);
    let was_own = fault::is_own();
    let before = WAY_OUT.get();
    // SAFETY: `run` takes this state.
    let is_good = unsafe { way_out::call(run::<T, F>, (&raw mut state).cast(), WAY_OUT.with(Cell::as_ptr)) };
    WAY_OUT.set(before);
    if !is_good {
        fault::set_own(was_own);
        std::mem::forget(state);
        return None;
    }
    state.1
}

fn run_work<T, F: FnOnce() -> T>(state: *mut c_void) {
    // SAFETY: both callers give this state.
    let (work, result) = unsafe { &mut *state.cast::<(Option<F>, Option<T>)>() };
    *result = work.take().map(|work| work());
}

/// A copy of the process has only the thread that made it.
extern "C" fn on_fork() {
    if !THE_HOST.load(SeqCst).is_null() || IS_ENDING.load(SeqCst) {
        set_why("this process is a copy");
        DEAD.store(class::DEAD, SeqCst);
        IS_BROKEN.store(true, SeqCst);
        IS_COPY.store(true, SeqCst);
        INSIDE.store(0, SeqCst);
    }
}

// ---- For the evaluator ----

/// Whether the host has what `look` finds. It stays so.
pub(super) fn has(look: impl FnOnce(&Host) -> bool) -> bool {
    look(the_host())
}

/// Whether this process is a copy that has only one thread of the evaluator or of the host. See `on_fork`.
pub(super) fn is_copy() -> bool {
    IS_COPY.load(Relaxed)
}

/// The questions from now on have no other answer than an error of this class. The threads are in order.
pub(super) fn refuse(class: u32, why: &str) {
    set_why(why);
    DEAD.store(class, SeqCst);
}

/// For the functions of the host that any thread can call. None of them starts after the end of the evaluator, and nothing uses
/// what they gave.
pub(super) fn any<T>(call: impl FnOnce(&Host) -> T) -> T {
    inside(|host| {
        let seat = leave_seat();
        let result = call(host);
        (result, is_back(seat))
    })
}

/// `any` for a function that never waits. A helper keeps its seat, so it can be in the middle of an operation.
pub(super) fn at_once<T>(call: impl FnOnce(&Host) -> T) -> T {
    // A function of the host can give this thread something that needs memory.
    if IS_INSIDE.get() { call(the_host()) } else { inside(|host| (call(host), true)) }
}

fn inside<T>(call: impl FnOnce(&Host) -> (T, bool)) -> T {
    // `is_waker` can come between two lines.
    IS_INSIDE.set(true);
    INSIDE.fetch_add(1, SeqCst);
    let result = is_whole().then(|| call(the_host()));
    INSIDE.fetch_sub(1, SeqCst);
    IS_INSIDE.set(false);
    match result {
        Some((result, true)) if is_whole() => result,
        _ if WAY_OUT.get().is_null() => wait_for_ever(),
        _ => leave(),
    }
}

/// `any` for a function with a path. A collection can move the path if the main thread takes the seat.
pub(super) fn any_with<T>(path: &[u8], call: impl FnOnce(&Host, Text) -> T) -> T {
    let copy = SEAT.get().map(|_| path.to_vec());
    let path = Text::new(copy.as_deref().unwrap_or(path));
    any(|host| call(host, path))
}

/// For the functions of the host that only the asking thread can call: in `there`, or in one of `Functions` that says so.
pub(super) fn asking<T>(call: impl FnOnce(&Host) -> T) -> T {
    let was_own = fault::set_own(false);
    let place = WAY_OUT.replace(null_mut());
    let asker = ASKER.load(Relaxed);
    ASKER.store(0, Relaxed);
    let result = call(the_host());
    ASKER.store(asker, Relaxed);
    WAY_OUT.set(place);
    fault::set_own(was_own);
    result
}

/// Runs `work` on the stack of the host. Only the main thread of the evaluator can call it. The work can ask questions, and this
/// stack answers them.
pub fn there<T, F: FnOnce() -> T>(work: F) -> T {
    let mut state: (Option<F>, Option<T>) = (Some(work), None);
    let mut answer = Message::Job(Job { run: run_work::<T, F>, state: (&raw mut state).cast() });
    while let Message::Ask(question) = DESK.pass(HOST, answer) {
        NESTED.add();
        answer = Message::Answer((the_core().serve)(&question, true));
    }
    state.1.expect("the host did the work")
}

/// Answers the questions of the host until its end. For the stack of the evaluator.
pub fn serve(functions: &'static Functions) {
    let functions = *THE_CORE.get_or_init(|| functions);
    let mut failure = 0;
    while let Message::Ask(question) = DESK.pass(HOST, Message::Answer(failure)) {
        failure = (functions.serve)(&question, false);
    }
}

/// After this, the evaluator and its helpers have no contact with the host, and this stack goes on in a thread of its own. `why` is
/// not empty if the evaluator did not start.
pub(super) fn last_answer(why: &str) {
    LIMITS.iter().for_each(|limit| limit.store(null_mut(), SeqCst));
    set_why(why);
    DESK.pass(HOST, Message::Answer(u64::from(!why.is_empty())));
}

/// What the evaluator does from its start to its end.
pub type Work = Box<dyn FnOnce()>;

extern "C" fn run_on_stack(work: *mut c_void) -> ! {
    // SAFETY: `start` gives this work.
    let work = unsafe { Box::from_raw(work.cast::<Work>()) };
    work();
    DESK.pass(HOST, Message::Done);
    unreachable!()
}

/// A system with 1 GB of memory refuses the first one.
const STACKS: [usize; 2] = [1 << 30, 1 << 28];

/// Makes the stack for `work`, which starts at the first `pass`.
fn start(work: Work) -> Result<(), String> {
    let stack = STACKS.into_iter().find_map(context::Stack::new).ok_or("no memory for the stack")?;
    // SAFETY: the evaluator does not run.
    unsafe {
        *DESK.places[CORE as usize].get() = stack.start(run_on_stack, Box::into_raw(Box::new(work)).cast());
        #[cfg(feature = "sanitize")]
        {
            *DESK.fibers[CORE as usize].get() = context::fiber::create(0);
        }
    }
    *STACK.lock().unwrap_or_else(PoisonError::into_inner) = Some(stack);
    Ok(())
}

/// Lets the evaluator give its memory back after `last_answer`. The host does not wait for this.
fn finish() {
    fn run() {
        let is_good = on_this_thread(|| matches!(DESK.pass(CORE, Message::Done), Message::Done)) == Some(true);
        let stack = STACK.lock().unwrap_or_else(PoisonError::into_inner).take();
        // Somebody can have ended the evaluator on it, and then its frames stay.
        if !is_good {
            std::mem::forget(stack);
        }
        IS_FINISHED.store(1, SeqCst);
        futex::wake_all(&IS_FINISHED);
    }
    IS_FINISHED.store(0, SeqCst);
    let on_thread = || {
        fault::use_signal_stack();
        run();
    };
    match std::thread::Builder::new().spawn(on_thread) {
        Ok(thread) => *FINISHER.lock().unwrap_or_else(PoisonError::into_inner) = Some(thread.thread().clone()),
        Err(_) => run(),
    }
}

/// Waits for the end of `finish`.
fn wait_for_finish() {
    if let Some(thread) = FINISHER.lock().unwrap_or_else(PoisonError::into_inner).take() {
        thread.unpark();
    }
    while IS_FINISHED.load(SeqCst) == 0 {
        futex::sleep(&IS_FINISHED, 0, None);
    }
}

// ---- For Nix ----

/// Gives a message to the evaluator, and runs the functions of the host that it needs for the answer.
fn answered(mut message: Message) -> u64 {
    loop {
        match evaluator_works(message) {
            Some(Message::Answer(failure)) if is_whole() => return failure,
            Some(Message::Job(job))
                if is_whole() && on_this_thread(|| (job.run)(job.state)).is_some() && is_whole() =>
            {
                message = Message::Done;
            }
            _ => return DEAD_NUMBER,
        }
    }
}

/// Runs the evaluator until it has a message. `None` if it ended. The collector of the host can run in another thread, and it knows
/// only the stack of the host.
fn evaluator_works(message: Message) -> Option<Message> {
    type State = (Message, Option<Message>);
    extern "C" fn run(state: *mut c_void) {
        // SAFETY: the calls below give this state.
        let (message, answer) = unsafe { &mut *state.cast::<State>() };
        *answer = on_this_thread(|| DESK.pass(CORE, *message));
    }
    fault::lend_signal_stack();
    let mut state: State = (message, None);
    let to: *mut c_void = (&raw mut state).cast();
    match the_host().aside {
        Some(aside) => aside(the_host().own, run, to),
        None => run(to),
    }
    state.1
}

fn ask(question: Question) -> u64 {
    if DEAD.load(SeqCst) != 0 {
        return DEAD_NUMBER;
    }
    ASKED.add();
    let before = ASKER.load(Relaxed);
    // SAFETY: it only reads.
    ASKER.store(unsafe { libc::pthread_self() } as usize, Relaxed);
    let failure = answer(question);
    ASKER.store(before, Relaxed);
    if DEAD.load(SeqCst) != 0 { DEAD_NUMBER } else { failure }
}

fn answer(question: Question) -> u64 {
    if matches!(question.what, what::FORCE | what::ATTRIBUTE | what::JSON) {
        match on_this_thread(|| (the_core().quick)(&question)) {
            None => return DEAD_NUMBER,
            Some(true) => return 0,
            Some(false) => {}
        }
    }
    CROSSED.add();
    let active = ACTIVE.load(Relaxed);
    if active == 0 {
        STOPPED.store(false, SeqCst);
    }
    ACTIVE.store(active.wrapping_add(1), Relaxed);
    let failure = answered(Message::Ask(question));
    ACTIVE.store(active, Relaxed);
    failure
}

extern "C" fn force(_: *mut c_void, id: u64, pos: u64, depth: u32, out: *mut Value) -> u64 {
    ask(Question { what: what::FORCE, id, pos, depth, out, ..Question::default() })
}

extern "C" fn call(_: *mut c_void, id: u64, argument: *const Ref, pos: u64, depth: u32, out: *mut Value) -> u64 {
    ask(Question { what: what::CALL, id, argument, pos, depth, out, ..Question::default() })
}

extern "C" fn release(_: *mut c_void, values: *const u64, count: usize, errors: *const u64, error_count: usize) {
    // SAFETY: the host gives arrays with so many items, and they stay until the return.
    let released = unsafe { Released { values: items(values, count), errors: items(errors, error_count) } };
    ask(Question { what: what::RELEASE, more: (&raw const released).cast(), ..Question::default() });
}

extern "C" fn file(_: *mut c_void, path: Text, text: *const Text, depth: u32, out: *mut Value) -> u64 {
    ask(Question { what: what::FILE, path, text, depth, out, ..Question::default() })
}

extern "C" fn attribute(_: *mut c_void, id: u64, name: Text, pos: u64, depth: u32, out: *mut Attribute) -> u64 {
    let more = AttributeOf { name, out };
    ask(Question { what: what::ATTRIBUTE, id, pos, depth, more: (&raw const more).cast(), ..Question::default() })
}

extern "C" fn json(
    _: *mut c_void,
    id: u64,
    flags: u32,
    pos: u64,
    depth: u32,
    to: *mut c_void,
    put: Put,
    context: Put,
    wrong: Put,
) -> u64 {
    /// As `eval_core.h` says.
    const MOST_IN_PART: usize = 1 << 20;
    let mut answer = Json::default();
    let more = JsonFor { flags, out: &raw mut answer };
    let failure =
        ask(Question { what: what::JSON, id, pos, depth, more: (&raw const more).cast(), ..Question::default() });
    if failure == 0 {
        answer.text.chunks(MOST_IN_PART).for_each(|part| put(to, Text::new(part)));
        answer.contexts.iter().for_each(|elem| context(to, Text::new(elem)));
        if !answer.wrong.is_empty() {
            wrong(to, Text::new(&answer.wrong));
        }
    }
    failure
}

extern "C" fn soon(_: *mut c_void, values: *const Soon, count: usize, need: u32, depth: u32) {
    // SAFETY: the host gives an array with so many items.
    let more = SoonFor { values: unsafe { items(values, count) }, need };
    ask(Question { what: what::SOON, depth, more: (&raw const more).cast(), ..Question::default() });
}

extern "C" fn forget_files(_: *mut c_void) {
    ask(Question { what: what::FORGET, ..Question::default() });
}

extern "C" fn set_flags(_: *mut c_void, flags: u32) {
    ask(Question { what: what::FLAGS, id: flags.into(), ..Question::default() });
}

/// What the evaluator knows, without a question. It has no answer after its end.
fn read<T>(is_there: bool, read: impl FnOnce(&Functions) -> T) -> Option<T> {
    if is_there { on_this_thread(|| read(the_core())) } else { None }
}

fn is_whole() -> bool {
    !IS_BROKEN.load(SeqCst)
}

extern "C" fn look(_: *mut c_void, id: u64) -> i32 {
    read(DEAD.load(SeqCst) == 0, |core| (core.look)(id)).unwrap_or(state::WAITING)
}

extern "C" fn name(_: *mut c_void, name: u32) -> Text {
    read(is_whole(), |core| (core.name)(name)).unwrap_or_default()
}

extern "C" fn error(_: *mut c_void, number: u64, out: *mut Failure) {
    let failure = read(number != DEAD_NUMBER, |core| (core.error)(number));
    let dead = || Failure { class: DEAD.load(SeqCst), text: why(), ..Failure::default() };
    // SAFETY: the host has room for the answer.
    unsafe { *out = failure.unwrap_or_else(dead) };
}

extern "C" fn source(_: *mut c_void, file: u32, path: *mut Text, size: *mut usize) {
    let source = read(is_whole(), |core| (core.source)(file)).unwrap_or_default();
    // SAFETY: the host has room for the answer.
    unsafe { (*path, *size) = source };
}

extern "C" fn names(_: *mut c_void, names: *const Text, count: usize) {
    // SAFETY: the host gives the names of an array with so many items.
    let names = unsafe { items(names, count) };
    read(DEAD.load(SeqCst) == 0, |core| (core.names)(names));
}

extern "C" fn symbol(_: *mut c_void, name: Text) -> u32 {
    // SAFETY: the text of the host stays until the return.
    let name = unsafe { name.bytes() };
    read(DEAD.load(SeqCst) == 0, |core| (core.symbol)(name)).unwrap_or_default()
}

extern "C" fn statistics(_: *mut c_void, to: *mut c_void, put: PutNumber) {
    for (name, count) in [("asked", &ASKED), ("crossed", &CROSSED), ("nested", &NESTED)] {
        put(to, Text::new(name.as_bytes()), count.0.load(Relaxed));
    }
    for (name, count) in read(is_whole(), |core| (core.counts)()).unwrap_or_default() {
        put(to, Text::new(name.as_bytes()), count);
    }
}

/// A handler of a signal can call it, so it has no lock. The memory of the main thread of the evaluator stays until `end`, and for a
/// moment after it.
extern "C" fn stop(_: *mut c_void) {
    STOPPED.store(true, SeqCst);
    // The evaluator writes over the limit if this comes between its read and its write. It does not do so each time.
    for _ in 0..4 {
        if !was_stopped() {
            return;
        }
        lower(&LIMITS[0]);
        let pause = libc::timespec { tv_sec: 0, tv_nsec: 500_000 };
        // SAFETY: it only waits.
        unsafe { libc::nanosleep(&pause, null_mut()) };
    }
}

/// Bits of `wish`.
static WISHES: AtomicU32 = AtomicU32::new(0);

/// What the evaluator wants from the host between two questions.
pub fn set_wishes(wishes: u32) {
    WISHES.store(wishes, Relaxed);
}

extern "C" fn wishes(_: *mut c_void) -> u32 {
    WISHES.load(Relaxed)
}

extern "C" fn close_core(_: *mut c_void) {
    if !is_whole() {
        // The threads that are left never come back to the host. Their memory stays.
        while INSIDE.load(SeqCst) != 0 {
            std::thread::sleep(Duration::from_micros(20));
        }
        return;
    }
    answered(Message::End);
    if is_whole() {
        fault::uncatch();
        THE_HOST.store(null_mut(), SeqCst);
        finish();
        // Not before `finish`: another thread would find the end of the session before this one, and start a new one on its stack.
        IS_ENDING.store(true, SeqCst);
    }
}

fn close() {
    if is_whole() {
        wait_for_finish();
        fault::uncatch();
        THE_HOST.store(null_mut(), SeqCst);
        IS_USED.store(false, SeqCst);
    }
}

static OWN: Core = Core {
    version: EC_VERSION,
    size: size_of::<Core>() as u32,
    own: null_mut(),
    values: Values { force, call, look, name, error, release: Some(release) },
    file,
    source,
    names,
    forget_files,
    set_flags,
    statistics,
    stop,
    end: close_core,
    wishes: Some(wishes),
    text: None,
    attribute: Some(attribute),
    json: Some(json),
    walk: None,
    soon: Some(soon),
    symbol: Some(symbol),
};

/// `prepare` gives the work that calls `serve`, or says why there is none.
pub fn open(
    host: &'static Host,
    options: &Options,
    prepare: fn(&Options) -> Result<Work, String>,
) -> Result<&'static Core, String> {
    refusal(host, options).map_or(Ok(()), |reason| Err(reason.to_string()))?;
    if IS_ENDING.swap(false, SeqCst) {
        close();
    }
    if IS_USED.swap(true, SeqCst) {
        return Err("another evaluation of this process has the core".to_string());
    }
    static KNOWS_COPIES: OnceLock<bool> = OnceLock::new();
    // SAFETY: the function stays.
    KNOWS_COPIES.get_or_init(|| unsafe { libc::pthread_atfork(None, None, Some(on_fork)) == 0 });
    THE_HOST.store(std::ptr::from_ref(host).cast_mut(), SeqCst);
    DEAD.store(0, SeqCst);
    [&ASKED, &CROSSED, &NESTED].iter().for_each(|count| count.0.store(0, Relaxed));
    ACTIVE.store(0, Relaxed);
    WISHES.store(0, Relaxed);
    fault::catch_for_host();
    let result = prepare(options).and_then(start).and_then(|()| match answered(Message::Done) {
        0 => Ok(&OWN),
        _ => {
            if is_whole() {
                finish();
            }
            // SAFETY: nobody writes it now.
            Err(String::from_utf8_lossy(unsafe { why().bytes() }).into_owned())
        }
    });
    if result.is_err() {
        close();
    }
    result
}

fn refusal(host: &Host, options: &Options) -> Option<&'static str> {
    let (own_host, own_options) = (size_of::<Host>() as u32, size_of::<Options>() as u32);
    if !is_whole() {
        Some("the core of this process has ended with an error")
    } else if (host.version, host.size) != (EC_VERSION, own_host) {
        Some("the host has another version or size")
    } else if (options.version, options.size) != (EC_VERSION, own_options) {
        Some("the options have another version or size")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// They are two places, so an ARM processor can show the new limit before the reason for it.
    #[test]
    fn who_sees_the_limit_sees_the_reason() {
        const PLACE: usize = 63;
        for _ in 0..if cfg!(miri) { 12 } else { 1000 } {
            let limit = AtomicUsize::new(usize::MAX);
            watch(PLACE as u32, limit.as_ptr());
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while limit.load(Relaxed) != STOPPED_LIMIT {
                        std::hint::spin_loop();
                    }
                    assert!(was_stopped());
                });
                STOPPED.store(true, SeqCst);
                lower(&LIMITS[PLACE]);
            });
            unwatch(PLACE as u32);
            STOPPED.store(false, SeqCst);
        }
    }
}
