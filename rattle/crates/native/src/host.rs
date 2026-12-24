//! The host of the evaluator, if it is a library in another program. See `native/desk.c`.
//!
//! The functions in `asking` run on the thread of the host that waits for the evaluator. Any thread can call the other ones.

pub mod layout;

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Result};
use std::sync::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread::JoinHandle;

use layout::{Functions, Object, Text};

/// Functions that add something to a value of the caller. The first argument is its address.
type Put = extern "C" fn(*mut u8, Text);
type PutEntry = extern "C" fn(*mut u8, Text, u32);

unsafe extern "C" {
    fn native_open(
        host: *const u8,
        options: *const u8,
        why: *mut u8,
        room: usize,
        start: extern "C" fn(&layout::Options, *mut u8, usize) -> i32,
        join: extern "C" fn(),
    ) -> *const u8;
    fn native_functions(functions: *const Functions);
    fn native_serve(failure: u64);
    fn native_last_answer(text: *const u8, size: usize);
    fn native_watch(thread: u32, limit: *mut usize);
    fn native_was_stopped() -> i32;
    fn native_end(text: *const u8, size: usize) -> !;
    fn native_refuse(class: u32, text: *const u8, size: usize);
    fn native_on_host(run: extern "C" fn(*mut u8), argument: *mut u8);
    fn native_host_type(path: Text, out: *mut u32) -> u64;
    fn native_host_read(path: Text, to: *mut u8, put: Put) -> u64;
    fn native_host_list(path: Text, to: *mut u8, put: PutEntry) -> u64;
    fn native_host_locate(path: Text, to: *mut u8, put: Put) -> u64;
    fn native_host_references(path: Text, is_valid: *mut u32, to: *mut u8, put: Put) -> u64;
    fn native_host_add(object: *const Object, to: *mut u8, put: extern "C" fn(*mut u8, Text));
    fn native_host_need(path: Text);
}

static HAS_HOST: AtomicBool = AtomicBool::new(false);

/// Whether the evaluator works for a host. Then it has no other contact with the outside.
#[inline(always)]
pub fn is_there() -> bool {
    HAS_HOST.load(Relaxed)
}

/// The host is there, with this store folder and this folder for `~/`.
pub fn start(store: &[u8], home: Vec<u8>) {
    *places() = Some(Places { store: [store, b"/"].concat(), home, known: HashMap::new() });
    HAS_HOST.store(true, Relaxed);
}

/// The folder of `~/`.
pub fn home() -> Vec<u8> {
    PLACES.read().expect("no panic").as_ref().map(|places| places.home.clone()).unwrap_or_default()
}

/// `stop` makes this limit of a thread very low. Then the thread asks `was_stopped`. The place stays until `unwatch`, and that
/// of thread 0 until the end.
pub fn watch(thread: u32, limit: *mut usize) {
    unsafe { native_watch(thread, limit) }
}

pub fn unwatch(thread: u32) {
    unsafe { native_watch(thread, std::ptr::null_mut()) }
}

/// Whether the host wants the end of the question that runs now.
#[inline]
pub fn was_stopped() -> bool {
    unsafe { native_was_stopped() != 0 }
}

/// `eval_core_open`: `start` starts the thread that calls `serve`, after the tests of the versions and of the processor.
pub fn open(host: *const u8, options: *const u8, why: *mut u8, room: usize, start: Start) -> *const u8 {
    *START.write().expect("no panic") = Some(start);
    unsafe { native_open(host, options, why, room, start_or_say_why, join) }
}

type Start = fn(&layout::Options) -> std::result::Result<JoinHandle<()>, String>;

static START: RwLock<Option<Start>> = RwLock::new(None);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

extern "C" fn join() {
    if let Some(thread) = THREAD.lock().expect("no panic").take() {
        // A panic does not come here: it ends in `end`.
        let _ = thread.join();
    }
}

extern "C" fn start_or_say_why(options: &layout::Options, why: *mut u8, room: usize) -> i32 {
    let start = START.read().expect("no panic").expect("`open` has set it");
    let reason = match start(options) {
        Ok(thread) => {
            *THREAD.lock().expect("no panic") = Some(thread);
            return 1;
        }
        Err(reason) => reason,
    };
    let size = reason.len().min(room - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(reason.as_ptr(), why, size);
        why.add(size).write(0);
    }
    0
}

/// Ends the evaluator. Without a host, this ends the process.
pub fn end(text: &str) -> ! {
    unsafe { native_end(text.as_ptr(), text.len()) }
}

/// Who can do what this evaluator cannot do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum Other {
    /// `EC_CAREFUL`: an evaluator that works in order.
    InOrder = 100,
    /// `EC_DEAD`: only the host.
    Host = 101,
}

/// The questions from now on have no other answer than this.
pub fn refuse(other: Other, why: &str) {
    unsafe { native_refuse(other as u32, why.as_ptr(), why.len()) }
}

/// Answers questions until the end.
pub fn serve(functions: &Functions) {
    unsafe {
        native_functions(functions);
        native_serve(0);
    }
}

/// Tells the host that the evaluator has ended. After this, the thread uses nothing that belongs to the evaluator. `why` is not
/// empty if it did not start.
pub fn last_answer(why: &str) {
    HAS_HOST.store(false, Relaxed);
    *places() = None;
    unsafe { native_last_answer(why.as_ptr(), why.len()) }
}

/// An error of the host is an `Error` with a number below 0.
pub fn number_of(error: &Error) -> Option<u64> {
    error.raw_os_error().filter(|&number| number < 0).map(|number| number.unsigned_abs() as u64)
}

fn checked(failure: u64) -> Result<()> {
    if failure == 0 { Ok(()) } else { Err(Error::from_raw_os_error(-(failure as i32))) }
}

fn address<T>(of: &mut T) -> *mut u8 {
    std::ptr::from_mut(of).cast()
}

extern "C" fn put_bytes(to: *mut u8, part: Text) {
    unsafe { (*to.cast::<Vec<u8>>()).extend_from_slice(part.bytes()) }
}

extern "C" fn put_text(to: *mut u8, part: Text) {
    unsafe { (*to.cast::<Vec<Vec<u8>>>()).push(part.bytes().to_vec()) }
}

extern "C" fn put_entry(to: *mut u8, name: Text, kind: u32) {
    unsafe { (*to.cast::<Vec<(Vec<u8>, i32)>>()).push((name.bytes().to_vec(), kind as i32)) }
}

struct Places {
    /// With a slash at its end.
    store: Vec<u8>,
    home: Vec<u8>,
    /// For each store object, the folder where the evaluator can read it without the host.
    known: HashMap<Vec<u8>, Option<Vec<u8>>>,
}

static PLACES: RwLock<Option<Places>> = RwLock::new(None);

fn places() -> std::sync::RwLockWriteGuard<'static, Option<Places>> {
    PLACES.write().expect("no panic")
}

/// The path for the system if the host lets the evaluator read it. None: only the host can.
pub fn direct(path: &[u8]) -> Option<Cow<'_, [u8]>> {
    let (end, known) = {
        let places = PLACES.read().expect("no panic");
        let places = places.as_ref()?;
        let rest = path.strip_prefix(&places.store[..])?;
        let end = places.store.len() + rest.iter().position(|&c| c == b'/').unwrap_or(rest.len());
        (end, places.known.get(&path[..end]).cloned())
    };
    let object = &path[..end];
    let place = known.unwrap_or_else(|| {
        let place = locate(object);
        if let Some(places) = places().as_mut() {
            places.known.insert(object.to_vec(), place.clone());
        }
        place
    })?;
    Some(if place == object { path.into() } else { [&place[..], &path[end..]].concat().into() })
}

fn locate(folder: &[u8]) -> Option<Vec<u8>> {
    let mut found: Vec<Vec<u8>> = Vec::new();
    let failure = unsafe { native_host_locate(Text::new(folder), address(&mut found), put_text) };
    found.pop().filter(|_| failure == 0)
}

pub fn forget_places() {
    if let Some(places) = places().as_mut() {
        places.known.clear();
    }
}

const UNKNOWN: i32 = 6;

/// An `ec_file_type`.
pub fn kind(path: &[u8]) -> Result<i32> {
    let mut kind = 0;
    checked(unsafe { native_host_type(Text::new(path), &mut kind) })?;
    if kind == 0 { Err(ErrorKind::NotFound.into()) } else { Ok(kind as i32) }
}

pub fn read_all(path: &[u8]) -> Result<Vec<u8>> {
    let mut text: Vec<u8> = Vec::new();
    checked(unsafe { native_host_read(Text::new(path), address(&mut text), put_bytes) })?;
    Ok(text)
}

/// The size of the file. If it is over the length of `to`, the bytes are not there.
pub fn read(path: &[u8], to: &mut [u8]) -> Result<usize> {
    let text = read_all(path)?;
    if let Some(room) = to.get_mut(..text.len()) {
        room.copy_from_slice(&text);
    }
    Ok(text.len())
}

/// The names in a folder with an `ec_file_type`. A regular file can be executable: only `kind` tells it. A file can be away
/// already, so only one of an unknown type is asked for.
pub fn list(path: &[u8]) -> Result<Vec<(Vec<u8>, i32)>> {
    let mut names: Vec<(Vec<u8>, i32)> = Vec::new();
    checked(unsafe { native_host_list(Text::new(path), address(&mut names), put_entry) })?;
    for (name, kind) in names.iter_mut().filter(|(_, kind)| *kind == UNKNOWN) {
        *kind = self::kind(&[path, b"/", name].concat())?;
    }
    Ok(names)
}

/// The references of a store object, or `None` if it is not valid.
pub fn references(path: &[u8]) -> Result<Option<Vec<Vec<u8>>>> {
    let (mut texts, mut is_valid): (Vec<Vec<u8>>, u32) = (Vec::new(), 0);
    checked(unsafe { native_host_references(Text::new(path), &mut is_valid, address(&mut texts), put_text) })?;
    Ok((is_valid == 1).then_some(texts))
}

/// What a new store object is.
pub enum Source<'s> {
    Derivation(&'s [u8]),
    Text(&'s [u8]),
    /// A path, and the files that a filter kept.
    Tree(&'s [u8], Option<&'s [&'s [u8]]>),
    Flat(&'s [u8]),
}

pub enum Given {
    Good,
    /// The source has changed. The store has it at this path.
    Changed(Vec<u8>),
    /// The host takes this object only if the evaluation needs it.
    TooEarly,
}

/// Gives a new store object to the host. With `is_early`, the evaluation perhaps does not need it: see `need`.
pub fn add(path: &[u8], references: &[&[u8]], source: Source, is_early: bool) -> Given {
    let texts = |texts: &[&[u8]]| -> Vec<Text> { texts.iter().map(|text| Text::new(text)).collect() };
    let (kind, text, source, kept) = match source {
        Source::Derivation(text) => (1, text, &b""[..], None),
        Source::Text(text) => (2, text, &b""[..], None),
        Source::Tree(source, kept) => (3, &b""[..], source, kept),
        Source::Flat(source) => (4, &b""[..], source, None),
    };
    let (references, names) = (texts(references), texts(kept.unwrap_or(&[])));
    let object = Object {
        kind,
        is_filtered: kept.is_some() as u32,
        path: Text::new(path),
        text: Text::new(text),
        source: Text::new(source),
        reference_count: references.len(),
        references: references.as_ptr(),
        kept_count: names.len(),
        kept: names.as_ptr(),
        is_early: is_early as u32,
        zero: 0,
    };
    let mut answers: Vec<Vec<u8>> = Vec::new();
    unsafe { native_host_add(&object, address(&mut answers), put_text) }
    match answers.pop() {
        None => Given::Good,
        Some(path) if path.is_empty() => Given::TooEarly,
        Some(path) => Given::Changed(path),
    }
}

/// Says that the evaluation needs an object that was early.
pub fn need(path: &[u8]) {
    unsafe { native_host_need(Text::new(path)) }
}

/// No `dyn`: Rattle prepares each type behind one when the program starts.
struct Job {
    run: fn(*mut u8),
    state: *mut u8,
}

extern "C" fn run_job(job: *mut u8) {
    let job = unsafe { &*job.cast::<Job>() };
    (job.run)(job.state)
}

fn run_work<T, F: FnOnce() -> T>(state: *mut u8) {
    let (work, result) = unsafe { &mut *state.cast::<(Option<F>, Option<T>)>() };
    *result = work.take().map(|work| work());
}

/// Runs `work` on the asking thread, while this one waits. Only the main thread of the evaluator can call it.
pub fn there<T, F: FnOnce() -> T>(work: F) -> T {
    let mut state: (Option<F>, Option<T>) = (Some(work), None);
    let mut job = Job { run: run_work::<T, F>, state: address(&mut state) };
    unsafe { native_on_host(run_job, address(&mut job)) };
    state.1.expect("the asking thread did the work")
}

/// What only the asking thread can call: in `there`, or in one of `Functions` that says so. What an answer points to stays until
/// the next call of `force`, `call`, `builtin` or `realise`.
pub mod asking {
    use super::layout::{Failure, MessageKind, Message, Ref, Text, Trace, Value};
    use super::{Put, address, put_text};

    unsafe extern "C" {
        fn native_host_force(id: u64, pos: u64, depth: u32, out: *mut Value) -> u64;
        fn native_host_call(id: u64, argument: *const Ref, pos: u64, depth: u32, out: *mut Value) -> u64;
        fn native_host_look(id: u64) -> i32;
        fn native_host_name(name: u32, out: *mut Text);
        fn native_host_error(number: u64, out: *mut Failure);
        fn native_host_message(message: *const Message);
        fn native_host_builtin(
            name: Text,
            pos: u64,
            arguments: *const Ref,
            count: usize,
            depth: u32,
            out: *mut Value,
        ) -> u64;
        fn native_host_realise(text: Text, contexts: *const Text, count: usize, to: *mut u8, put: Put) -> u64;
        fn native_host_place(pos: u64, to: *mut u8, put: Put, line: *mut u32, column: *mut u32);
    }

    /// The value, or the number of an error of the host.
    pub type Answer = Result<Value, u64>;

    fn answer(ask: impl FnOnce(&mut Value) -> u64) -> Answer {
        let mut value = Value::default();
        match ask(&mut value) {
            0 => Ok(value),
            number => Err(number),
        }
    }

    pub fn force(id: u64, pos: u64, depth: u32) -> Answer {
        answer(|out| unsafe { native_host_force(id, pos, depth, out) })
    }

    pub fn call(id: u64, argument: Ref, pos: u64, depth: u32) -> Answer {
        answer(|out| unsafe { native_host_call(id, &argument, pos, depth, out) })
    }

    pub fn builtin(name: &str, arguments: &[Ref], pos: u64, depth: u32) -> Answer {
        let (name, count) = (Text::new(name.as_bytes()), arguments.len());
        answer(|out| unsafe { native_host_builtin(name, pos, arguments.as_ptr(), count, depth, out) })
    }

    /// The text with the paths of the outputs.
    pub fn realise(text: &[u8], contexts: &[Vec<u8>]) -> Result<Vec<u8>, u64> {
        let contexts: Vec<Text> = contexts.iter().map(|text| Text::new(text)).collect();
        let mut out: Vec<Vec<u8>> = Vec::new();
        let (at, count, to) = (contexts.as_ptr(), contexts.len(), address(&mut out));
        match unsafe { native_host_realise(Text::new(text), at, count, to, put_text) } {
            0 => Ok(out.pop().unwrap_or_default()),
            number => Err(number),
        }
    }

    /// An `ec_state`.
    pub fn look(id: u64) -> i32 {
        unsafe { native_host_look(id) }
    }

    pub fn name(name: u32) -> Vec<u8> {
        let mut text = Text::default();
        unsafe {
            native_host_name(name, &mut text);
            text.bytes().to_vec()
        }
    }

    pub fn error(number: u64) -> Failure {
        let mut out = Failure::default();
        unsafe { native_host_error(number, &mut out) };
        out
    }

    pub fn message(kind: MessageKind, text: &[u8], pos: u64, traces: &[Trace]) {
        let (kind, text) = (kind as u32, Text::new(text));
        let (trace_count, traces) = (traces.len(), traces.as_ptr());
        unsafe { native_host_message(&Message { kind, zero: 0, text, pos, trace_count, traces }) }
    }

    /// The file, the line and the column of a place of the host.
    pub fn place(pos: u64) -> Option<(Vec<u8>, u32, u32)> {
        let (mut path, mut line, mut column): (Vec<Vec<u8>>, u32, u32) = (Vec::new(), 0, 0);
        unsafe { native_host_place(pos, address(&mut path), put_text, &mut line, &mut column) };
        Some((path.pop()?, line, column))
    }
}
