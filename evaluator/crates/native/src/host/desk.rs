//! The desk between Nix and the evaluator: one side works while the other one waits. The evaluator has a thread of its own,
//! with a large stack, so its end is only the end of that thread. The interface is `eval_core.h`.
//!
//! Nothing here can panic on the asking thread, except inside of `on_this_thread`: a panic outside of it would wait for ever.

use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::Ordering::{Acquire, Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use super::layout::{
    Attribute, AttributeOf, Core, EC_VERSION, Failure, Functions, Host, Json, JsonFor, Options, Put, PutNumber,
    Question, Ref, Released, Text, Value, Values,
};
use super::layout::{class, items, state, what};
use super::way_out;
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

#[repr(align(64))]
struct Desk {
    /// The side that works.
    turn: AtomicU32,
    asleep: [AtomicBool; 2],
    /// How many microseconds each side waits awake.
    awake: [AtomicU32; 2],
    message: UnsafeCell<Message>,
}

// SAFETY: only the side that has the turn uses the message.
unsafe impl Sync for Desk {}

static DESK: Desk = Desk {
    turn: AtomicU32::new(HOST as u32),
    asleep: [const { AtomicBool::new(false) }; 2],
    awake: [const { AtomicU32::new(LONG_WAIT) }; 2],
    message: UnsafeCell::new(Message::Done),
};

/// To wake a thread takes 20 to 90 us, and Nix can ask 300,000 questions with some microseconds between them. After a wait that
/// was longer, the side sleeps early the next time.
const SHORT_WAIT: u32 = 20;
const LONG_WAIT: u32 = 2000;
static HAS_ONE_PROCESSOR: AtomicBool = AtomicBool::new(false);

impl Desk {
    fn give(&self, to: Side, message: Message) {
        // SAFETY: this side has the turn.
        unsafe { *self.message.get() = message };
        self.turn.store(to as u32, SeqCst);
        if self.asleep[to as usize].load(SeqCst) {
            futex::wake_all(&self.turn);
        }
    }

    /// After `wait`.
    fn message(&self) -> Message {
        // SAFETY: this side has the turn.
        unsafe { *self.message.get() }
    }

    fn is_turn_of(&self, side: Side) -> bool {
        self.turn.load(Acquire) == side as u32
    }

    fn wait(&self, side: Side) {
        if !self.is_turn_of(side) {
            self.wait_long(side);
        }
    }

    fn wait_long(&self, side: Side) {
        let start = Instant::now();
        let (asleep, awake) = (&self.asleep[side as usize], &self.awake[side as usize]);
        if !HAS_ONE_PROCESSOR.load(Relaxed) && self.waits_awake(side, start, awake.load(Relaxed)) {
            return;
        }
        asleep.store(true, SeqCst);
        loop {
            let now = self.turn.load(SeqCst);
            if now == side as u32 {
                break;
            }
            let most = matches!(side, HOST).then_some(Duration::from_millis(50));
            if futex::sleep(&self.turn, now, most) {
                lower_limits();
            }
        }
        asleep.store(false, SeqCst);
        let was_short = start.elapsed().as_micros() < LONG_WAIT.into();
        awake.store(if was_short { LONG_WAIT } else { SHORT_WAIT }, Relaxed);
    }

    fn waits_awake(&self, side: Side, start: Instant, most: u32) -> bool {
        loop {
            for _ in 0..100 {
                if self.is_turn_of(side) {
                    return true;
                }
                std::hint::spin_loop();
            }
            if start.elapsed().as_micros() >= most.into() {
                return false;
            }
        }
    }
}

static THE_HOST: AtomicPtr<Host> = AtomicPtr::new(null_mut());
/// From the start of `open` to the end of `close`.
static IS_USED: AtomicBool = AtomicBool::new(false);
/// The host has let the evaluator go, and its main thread still gives the memory back. One `open` takes this and waits for it.
static IS_ENDING: AtomicBool = AtomicBool::new(false);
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
/// So the asking thread writes it again. The number is below all addresses of a stack, also after some thousands of calls.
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
    STOPPED.load(Relaxed)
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
    /// Where the asking thread goes on if the evaluator ends on it.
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
    end(text, |_| {})
}

/// The same with a line for the user.
pub(crate) fn on_fault(text: &str) -> ! {
    end(text, fault::report)
}

fn end(text: &str, report: fn(&str)) -> ! {
    static HAS_ENDED: AtomicBool = AtomicBool::new(false);
    if !HAS_ENDED.swap(true, SeqCst) {
        report(text);
        set_why(text);
        DEAD.store(class::DEAD, SeqCst);
        IS_BROKEN.store(true, SeqCst);
        STOPPED.store(true, SeqCst);
        lower_limits();
    }
    // A signal can come in a function of the host. This thread never goes on there, and `close_core` must not wait for it.
    if IS_INSIDE.replace(false) {
        INSIDE.fetch_sub(1, SeqCst);
    }
    let place = WAY_OUT.get();
    if !place.is_null() {
        fault::unblock();
        // SAFETY: the call runs, because it puts the old place back at its end. What the frames of the evaluator own stays for
        // ever, and nobody uses it.
        unsafe { way_out::leave(place) }
    }
    DESK.turn.store(HOST as u32, SeqCst);
    futex::wake_all(&DESK.turn);
    wait_for_ever()
}

fn wait_for_ever() -> ! {
    loop {
        // SAFETY: it only waits for a signal.
        unsafe { libc::pause() };
    }
}

/// Runs code of the evaluator on the asking thread. None if the evaluator ended there.
pub(super) fn on_this_thread<T, F: FnOnce() -> T>(work: F) -> Option<T> {
    extern "C" fn run<T, F: FnOnce() -> T>(state: *mut c_void) {
        run_work::<T, F>(state)
    }
    let mut state: (Option<F>, Option<T>) = (Some(work), None);
    let was_own = fault::set_own(true);
    let before = WAY_OUT.get();
    // SAFETY: `run` takes this state.
    let is_good = unsafe { way_out::call(run::<T, F>, (&raw mut state).cast(), WAY_OUT.with(Cell::as_ptr)) };
    WAY_OUT.set(before);
    fault::set_own(was_own);
    if !is_good {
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

/// For the functions of the host that any thread can call. None of them starts after the end of the evaluator.
pub(super) fn any<T>(call: impl FnOnce(&Host) -> T) -> T {
    INSIDE.fetch_add(1, SeqCst);
    if IS_BROKEN.load(SeqCst) {
        INSIDE.fetch_sub(1, SeqCst);
        wait_for_ever()
    }
    IS_INSIDE.set(true);
    let seat = leave_seat();
    let result = call(the_host());
    let is_back = is_back(seat);
    IS_INSIDE.set(false);
    INSIDE.fetch_sub(1, SeqCst);
    if !is_back {
        wait_for_ever();
    }
    result
}

/// `any` for a function with a path. A collection can move the path if the main thread takes the seat.
pub(super) fn any_with<T>(path: &[u8], call: impl FnOnce(&Host, Text) -> T) -> T {
    let copy = SEAT.get().map(|_| path.to_vec());
    let path = Text::new(copy.as_deref().unwrap_or(path));
    any(|host| call(host, path))
}

/// For the functions of the host that only the asking thread can call: in `there`, or in one of `Functions` that says so.
pub(super) fn asking<T>(call: impl FnOnce(&Host) -> T) -> T {
    let place = WAY_OUT.replace(null_mut());
    let was_own = fault::set_own(false);
    let result = call(the_host());
    fault::set_own(was_own);
    WAY_OUT.set(place);
    result
}

/// Runs `work` on the asking thread, while this one waits. Only the main thread of the evaluator can call it. The work can ask
/// questions, and this thread answers them.
pub fn there<T, F: FnOnce() -> T>(work: F) -> T {
    let mut state: (Option<F>, Option<T>) = (Some(work), None);
    DESK.give(HOST, Message::Job(Job { run: run_work::<T, F>, state: (&raw mut state).cast() }));
    loop {
        DESK.wait(CORE);
        let Message::Ask(question) = DESK.message() else { break };
        NESTED.add();
        DESK.give(HOST, Message::Answer((the_core().serve)(&question, true)));
    }
    state.1.expect("the asking thread did the work")
}

/// The main thread of the evaluator, from its start to its end.
pub fn serve(functions: &'static Functions) {
    let functions = *THE_CORE.get_or_init(|| functions);
    let mut failure = 0;
    loop {
        DESK.give(HOST, Message::Answer(failure));
        DESK.wait(CORE);
        let Message::Ask(question) = DESK.message() else { return };
        failure = (functions.serve)(&question, false);
    }
}

/// After this, the thread and its helpers have no contact with the host. `why` is not empty if it did not start.
pub(super) fn last_answer(why: &str) {
    LIMITS.iter().for_each(|limit| limit.store(null_mut(), SeqCst));
    set_why(why);
    DESK.give(HOST, Message::Answer(u64::from(!why.is_empty())));
}

// ---- For Nix ----

/// Waits for the answer, and runs the functions of the host that the evaluator needs for it.
fn answered() -> u64 {
    loop {
        DESK.wait(HOST);
        if !is_whole() {
            return DEAD_NUMBER;
        }
        match DESK.message() {
            Message::Answer(failure) => return failure,
            Message::Job(job) if on_this_thread(|| (job.run)(job.state)).is_some() && is_whole() => {
                DESK.give(CORE, Message::Done);
            }
            _ => return DEAD_NUMBER,
        }
    }
}

fn ask(question: Question) -> u64 {
    if DEAD.load(SeqCst) != 0 {
        return DEAD_NUMBER;
    }
    ASKED.add();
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
    DESK.give(CORE, Message::Ask(question));
    let failure = answered();
    ACTIVE.store(active, Relaxed);
    if DEAD.load(SeqCst) != 0 { DEAD_NUMBER } else { failure }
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

extern "C" fn statistics(_: *mut c_void, to: *mut c_void, put: PutNumber) {
    for (name, count) in [("asked", &ASKED), ("crossed", &CROSSED), ("nested", &NESTED)] {
        put(to, Text::new(name.as_bytes()), count.0.load(Relaxed));
    }
    for (name, count) in read(is_whole(), |core| (core.counts)()).unwrap_or_default() {
        put(to, Text::new(name.as_bytes()), count);
    }
}

/// A handler of a signal can call it, so it has no lock. The memory of the main thread of the evaluator stays until `end`.
extern "C" fn stop(_: *mut c_void) {
    STOPPED.store(true, SeqCst);
    lower(&LIMITS[0]);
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
    DESK.give(CORE, Message::End);
    answered();
    if is_whole() {
        fault::uncatch();
        THE_HOST.store(null_mut(), SeqCst);
        IS_ENDING.store(true, SeqCst);
    }
}

fn close() {
    if is_whole() {
        super::join();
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
};

/// `start` starts the thread that calls `serve`, or says why not.
pub(super) fn open(
    host: &'static Host,
    options: &Options,
    start: impl FnOnce(&Options) -> Result<(), String>,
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
    DESK.turn.store(CORE as u32, SeqCst);
    [&ASKED, &CROSSED, &NESTED].iter().for_each(|count| count.0.store(0, Relaxed));
    ACTIVE.store(0, Relaxed);
    WISHES.store(0, Relaxed);
    DESK.awake.iter().for_each(|awake| awake.store(LONG_WAIT, Relaxed));
    HAS_ONE_PROCESSOR.store(super::processors() == 1, Relaxed);
    fault::catch_for_host();
    let result = start(options).and_then(|()| match answered() {
        0 => Ok(&OWN),
        // SAFETY: nobody writes it now.
        _ => Err(String::from_utf8_lossy(unsafe { why().bytes() }).into_owned()),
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
