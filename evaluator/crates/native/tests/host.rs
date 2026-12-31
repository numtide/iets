//! A small host and a small evaluator, on both sides of the desk. It is a process of its own, because the end of the second
//! evaluator is for ever.

use std::ffi::c_void;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use native::host::layout::{
    Core, EC_VERSION, Failure, Functions, Host, Options, Question, Text, Value, Values, class, what,
};
use native::host::layout::{Message, Object, Put, PutEntry, PutNumber, Ref};
use native::host::{self, Given, Source, asking};

const PLAIN: u64 = 1;
const OF_HOST: u64 = 2;
const WRONG: u64 = 3;
const ENDLESS: u64 = 4;
const QUICK: u64 = 5;
const WILD: u64 = 6;
const MISSING: u64 = 7;
const NEW_OBJECTS: u64 = 8;
const KILLED: u64 = 9;
const ENDS_ELSEWHERE: u64 = 10;
const RECURSION: u64 = 11;
const ENDS_WITH_LOCK: u64 = 12;
const ENDS_IN_HOST: u64 = 13;

static LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);
static ASKED_INSIDE: AtomicU32 = AtomicU32::new(0);
static ASIDE: AtomicU32 = AtomicU32::new(0);
static NAMES: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
static NEEDED: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

fn number(number: i64) -> Value {
    Value { number, ..Value::default() }
}

fn serve(question: &Question, is_nested: bool) -> u64 {
    LIMIT.store(usize::MAX, SeqCst);
    match question.id {
        PLAIN => question.answer(number(if is_nested { 10 } else { 42 })),
        OF_HOST => match host::there(|| asking::force(1, 0, question.depth)) {
            Ok(value) => question.answer(number(value.number + 1)),
            Err(failure) => return failure,
        },
        WRONG => return 5,
        ENDLESS => {
            while LIMIT.load(SeqCst) == usize::MAX {
                std::hint::spin_loop();
            }
            assert!(host::was_stopped());
            return 6;
        }
        // Another thread of the evaluator ends it, while this one waits.
        ENDS_ELSEWHERE => {
            std::thread::spawn(|| {
                native::fault::use_signal_stack();
                fault_now();
            });
            loop {
                std::thread::sleep(Duration::from_millis(1));
                host::while_waiting();
            }
        }
        // The same, but this one waits at a lock.
        ENDS_WITH_LOCK => {
            static LOCK: Mutex<()> = Mutex::new(());
            static IS_LOCKED: std::sync::Barrier = std::sync::Barrier::new(2);
            std::thread::spawn(|| {
                native::fault::use_signal_stack();
                let _lock = LOCK.lock();
                IS_LOCKED.wait();
                fault_now();
            });
            IS_LOCKED.wait();
            let _lock = LOCK.lock();
            unreachable!()
        }
        // The same, but this one is in a slow function of the host.
        ENDS_IN_HOST => {
            std::thread::spawn(|| {
                native::fault::use_signal_stack();
                fault_now();
            });
            let _ = host::kind(b"/slow");
            unreachable!()
        }
        RECURSION => question.answer(number(endless(question.id) as i64)),
        MISSING => {
            let kind = host::kind(b"/none").unwrap_err().kind();
            question.answer(number((kind == std::io::ErrorKind::NotFound) as i64));
        }
        NEW_OBJECTS => {
            let add = |path: &[u8], is_early| host::add(path, &[], Source::Flat(b"/source", None), is_early);
            assert!(matches!(add(b"/good", false), Given::Good));
            assert!(matches!(add(b"/good", true), Given::TooEarly));
            assert!(matches!(add(b"/old", false), Given::Changed(path) if path == b"/new"));
            host::need(b"/good");
            question.answer(number(3));
        }
        _ => {}
    }
    0
}

fn fault_now() {
    // SAFETY: none. The handler has to end this evaluator, and not the process.
    unsafe { std::ptr::without_provenance_mut::<u32>(0x1234).write_volatile(1) };
}

#[inline(never)]
fn endless(depth: u64) -> u64 {
    if depth == u64::MAX {
        return 0;
    }
    let room = std::hint::black_box([depth; 100]);
    endless(room[7] + 1) + room[3]
}

fn quick(question: &Question) -> bool {
    if question.id == WILD {
        fault_now();
    }
    if question.id == KILLED {
        let command = format!("kill -ABRT {}", std::process::id());
        Command::new("sh").args(["-c", &command]).status().unwrap();
        // The signal can come some time after `kill` has ended, and the answer ends the process.
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
    if question.id == QUICK {
        question.answer(number(7));
    }
    question.id == QUICK
}

fn error(number: u64) -> Failure {
    Failure { class: class::EVAL, text: Text::new(b"wrong"), pos: number, ..Failure::default() }
}

static FUNCTIONS: Functions = Functions {
    serve,
    quick,
    look: |_| 1,
    name: |_| Text::new(b"name"),
    error,
    source: |_| (Text::new(b"/file"), 3),
    counts: || vec![("a", 1), ("b", 2)],
    names: |names| NAMES.lock().unwrap().extend(names.iter().map(|name| unsafe { name.bytes() }.to_vec())),
    symbol: |name| name.len() as u32,
};

fn start(_: &Options) -> Result<host::Work, String> {
    Ok(Box::new(|| {
        host::start(b"/nix/store", Vec::new());
        host::watch(0, LIMIT.as_ptr());
        host::serve(&FUNCTIONS);
        host::last_answer("");
    }))
}

/// `own` is the core that the host asks again.
extern "C" fn host_force(own: *mut c_void, id: u64, _: u64, depth: u32, out: *mut Value) -> u64 {
    // SAFETY: the test puts the address of this place into the table.
    let core = unsafe { *own.cast::<*const Core>() };
    ASKED_INSIDE.fetch_add(1, SeqCst);
    unsafe { ((*core).values.force)(null_mut(), id, 0, depth, out) }
}

extern "C" fn no_call(_: *mut c_void, _: u64, _: *const Ref, _: u64, _: u32, _: *mut Value) -> u64 {
    9
}
extern "C" fn no_look(_: *mut c_void, _: u64) -> i32 {
    0
}
extern "C" fn no_name(_: *mut c_void, _: u32) -> Text {
    Text::default()
}
extern "C" fn no_error(_: *mut c_void, _: u64, _: *mut Failure) {}
static LOCK_OF_HOST: Mutex<()> = Mutex::new(());

extern "C" fn no_file(_: *mut c_void, path: Text, out: *mut u32) -> u64 {
    // SAFETY: the evaluator has room for the answer, and has the path.
    unsafe { *out = 0 };
    if unsafe { path.bytes() } == b"/slow" {
        let _lock = LOCK_OF_HOST.lock();
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    0
}
extern "C" fn no_text(_: *mut c_void, _: Text, _: *mut c_void, _: Put) -> u64 {
    9
}
extern "C" fn no_content(_: *mut c_void, _: Text, _: u64, _: *mut u64, _: *mut c_void, _: Put) -> u64 {
    9
}
extern "C" fn no_list(_: *mut c_void, _: Text, _: *mut c_void, _: PutEntry) -> u64 {
    9
}
extern "C" fn no_references(_: *mut c_void, _: Text, _: *mut u32, _: *mut c_void, _: Put) -> u64 {
    9
}
extern "C" fn add_object(_: *mut c_void, object: *const Object, to: *mut c_void, put: Put) -> u64 {
    // SAFETY: the evaluator gives a whole object.
    let object = unsafe { &*object };
    if object.is_early != 0 {
        put(to, Text::default());
    } else if unsafe { object.path.bytes() } == b"/old" {
        put(to, Text::new(b"/new"));
    }
    0
}
extern "C" fn need_object(_: *mut c_void, path: Text) {
    // SAFETY: the evaluator has the bytes.
    NEEDED.lock().unwrap().push(unsafe { path.bytes() }.to_vec());
}
extern "C" fn no_message(_: *mut c_void, _: *const Message) {}
extern "C" fn no_builtin(_: *mut c_void, _: Text, _: u64, _: *const Ref, _: usize, _: u32, _: *mut Value) -> u64 {
    9
}
extern "C" fn no_build(_: *mut c_void, _: Text, _: *const Text, _: usize, _: *mut c_void, _: Put) -> u64 {
    9
}
extern "C" fn no_place(_: *mut c_void, _: u64, _: *mut c_void, _: Put, _: *mut u32, _: *mut u32) {}
extern "C" fn no_source(_: *mut c_void, _: Text, _: u32, _: *mut Value) -> u64 {
    9
}

extern "C" fn aside(_: *mut c_void, run: extern "C" fn(*mut c_void), state: *mut c_void) {
    ASIDE.fetch_add(1, SeqCst);
    run(state);
}

fn a_host(core: *mut *const Core) -> &'static Host {
    Box::leak(Box::new(Host {
        version: EC_VERSION,
        size: size_of::<Host>() as u32,
        own: core.cast(),
        values: Values {
            force: host_force,
            call: no_call,
            look: no_look,
            name: no_name,
            error: no_error,
            release: None,
        },
        kind: no_file,
        read: no_content,
        list: no_list,
        locate: no_text,
        references: no_references,
        add: add_object,
        need: need_object,
        message: no_message,
        builtin: no_builtin,
        realise: no_build,
        place: no_place,
        file: no_source,
        shown: None,
        reads: None,
        recall: None,
        keep: None,
        aside: Some(aside),
        known: None,
        memory: None,
    }))
}

fn options() -> Options {
    // SAFETY: numbers, texts without bytes, and pointers to no items.
    let mut options: Options = unsafe { std::mem::zeroed() };
    options.version = EC_VERSION;
    options.size = size_of::<Options>() as u32;
    options
}

fn force(core: &Core, id: u64) -> Result<i64, u64> {
    let mut out = Value::default();
    match (core.values.force)(null_mut(), id, 0, 0, &mut out) {
        0 => Ok(out.number),
        failure => Err(failure),
    }
}

fn failure(core: &Core, number: u64) -> (u32, String) {
    let mut out = Failure::default();
    (core.values.error)(null_mut(), number, &mut out);
    (out.class, String::from_utf8_lossy(unsafe { out.text.bytes() }).into_owned())
}

extern "C" fn add_count(to: *mut c_void, name: Text, count: u64) {
    // SAFETY: the test gives this list.
    unsafe { (*to.cast::<Vec<(Vec<u8>, u64)>>()).push((name.bytes().to_vec(), count)) }
}

fn handler_of(signal: i32) -> usize {
    // SAFETY: it only reads the handler.
    unsafe {
        let mut now: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut now);
        now.sa_sigaction
    }
}

fn a_place() -> *mut *const Core {
    std::ptr::from_mut(Box::leak(Box::new(std::ptr::null())))
}

/// Runs a test again, alone and in another process, which gets `IS_CHILD`.
fn in_a_child(test: &str) -> Output {
    let mut child = Command::new(std::env::current_exe().unwrap());
    // With one thread, the test runs on the main thread, which gets a signal from outside.
    child.args(["--exact", test, "--nocapture", "--test-threads=1"]).env("IS_CHILD", "").output().unwrap()
}

fn is_child() -> bool {
    std::env::var_os("IS_CHILD").is_some()
}

#[test]
fn a_signal_from_outside_ends_the_process() {
    if is_child() {
        let core = host::open(a_host(a_place()), &options(), start).unwrap();
        let _ = force(core, KILLED);
        // Another thread can get the signal, and it can be late.
        std::thread::sleep(std::time::Duration::from_secs(20));
        std::process::exit(0);
    }
    let output = in_a_child("a_signal_from_outside_ends_the_process");
    assert_eq!(output.status.signal(), Some(libc::SIGABRT), "{output:?}");
}

#[test]
fn a_fault_leaves_one_line() {
    if is_child() {
        let core = host::open(a_host(a_place()), &options(), start).unwrap();
        assert_eq!(force(core, WILD), Err(1));
        std::process::exit(0);
    }
    let output = in_a_child("a_fault_leaves_one_line");
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(
        text.starts_with("warning: a fault ended the fast evaluator: invalid memory access at 0x1234, from"),
        "{text}"
    );
    assert_eq!((text.lines().count(), output.status.code()), (1, Some(0)));
}

#[test]
fn a_fault_in_another_thread_or_a_full_stack_ends_only_the_evaluator() {
    let fault = "error: invalid memory access";
    let parts =
        [(ENDS_ELSEWHERE, fault), (ENDS_WITH_LOCK, fault), (ENDS_IN_HOST, fault), (RECURSION, "error: stack overflow")];
    if let Some(part) = std::env::var_os("PART") {
        let (id, text) = parts[part.to_str().unwrap().parse::<usize>().unwrap()];
        let core = host::open(a_host(a_place()), &options(), start).unwrap();
        assert_eq!((force(core, PLAIN), force(core, id)), (Ok(42), Err(1)));
        assert!(failure(core, 1).1.starts_with(text), "{}", failure(core, 1).1);
        assert!(LOCK_OF_HOST.try_lock().is_ok(), "a function of the host did not end");
        (core.end)(null_mut());
        std::process::exit(0);
    }
    for part in ["0", "1", "2", "3"] {
        let name = "a_fault_in_another_thread_or_a_full_stack_ends_only_the_evaluator";
        let mut child = Command::new(std::env::current_exe().unwrap());
        let output = child.args(["--exact", name, "--nocapture"]).env("PART", part).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
}

#[test]
fn asks_answers_stops_and_ends() {
    assert_eq!(what::FORCE, 1);
    let place = a_place();
    let before = handler_of(libc::SIGSEGV);
    let the_host = a_host(place);

    let old = Options { version: EC_VERSION + 1, ..options() };
    let reason = host::open(the_host, &old, start).err();
    assert_eq!(reason.as_deref(), Some("the options have another version or size"));
    let reason = host::open(the_host, &options(), |_| Err("no thread".to_string())).err();
    assert_eq!(reason.as_deref(), Some("no thread"));

    for _ in 0..3 {
        ASIDE.store(0, SeqCst);
        let core = host::open(the_host, &options(), start).unwrap();
        // SAFETY: the evaluator does not run.
        unsafe { *place = core };
        assert_eq!(
            host::open(the_host, &options(), start).err().as_deref(),
            Some("another evaluation of this process has the core")
        );
        let of_core = handler_of(libc::SIGSEGV);
        assert!(of_core != before && handler_of(libc::SIGILL) == of_core);
        ASKED_INSIDE.store(0, SeqCst);
        for _ in 0..2000 {
            assert_eq!((force(core, PLAIN), force(core, QUICK)), (Ok(42), Ok(7)));
            assert_eq!((force(core, OF_HOST), force(core, WRONG)), (Ok(11), Err(5)));
        }
        assert_eq!(ASKED_INSIDE.load(SeqCst), 2000);
        // For the start, for each question that is not quick, for the one inside of another, and for the way back after that one.
        assert_eq!(ASIDE.load(SeqCst), 1 + 5 * 2000);
        // The next questions can come from another thread.
        let address = std::ptr::from_ref(core) as usize;
        std::thread::spawn(move || {
            // SAFETY: the core stays, and this thread is the only one that asks now.
            let core = unsafe { &*(address as *const Core) };
            assert_eq!((force(core, PLAIN), force(core, OF_HOST), force(core, QUICK)), (Ok(42), Ok(11), Ok(7)));
        })
        .join()
        .unwrap();
        assert_eq!(force(core, MISSING), Ok(1));
        assert_eq!(failure(core, 5), (class::EVAL, "wrong".to_string()));
        assert_eq!(unsafe { (core.values.name)(null_mut(), 1).bytes() }, b"name");
        assert_eq!(force(core, NEW_OBJECTS), Ok(3));
        (core.names)(null_mut(), [Text::new(b"a"), Text::new(b"b")].as_ptr(), 2);
        (core.names)(null_mut(), std::ptr::null(), 0);
        assert_eq!(core.symbol.unwrap()(null_mut(), Text::new(b"abc")), 3);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                (core.stop)(null_mut());
            });
            assert_eq!(force(core, ENDLESS), Err(6));
        });
        assert_eq!(force(core, PLAIN), Ok(42));

        let mut counts: Vec<(Vec<u8>, u64)> = Vec::new();
        let put: PutNumber = add_count;
        (core.statistics)(null_mut(), (&raw mut counts).cast(), put);
        assert_eq!(counts[2], (b"nested".to_vec(), 2001));
        assert_eq!((counts.len(), &counts[4]), (5, &(b"b".to_vec(), 2)));
        // SAFETY: the test sends no such signal. This host changes a handler while the core is there.
        unsafe { libc::signal(libc::SIGILL, libc::SIG_IGN) };
        (core.end)(null_mut());
        assert_eq!((handler_of(libc::SIGSEGV), handler_of(libc::SIGILL)), (before, libc::SIG_IGN));
    }
    assert_eq!(*NAMES.lock().unwrap(), [b"a", b"b"].repeat(3));
    assert_eq!(*NEEDED.lock().unwrap(), [b"/good"; 3]);

    let address = the_host as *const Host as usize;
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(move || {
                // SAFETY: only one of the threads has the core.
                let the_host = unsafe { &*(address as *const Host) };
                let mut done = 0;
                while done < 1000 {
                    let Ok(core) = host::open(the_host, &options(), start) else { continue };
                    assert_eq!(force(core, PLAIN), Ok(42));
                    (core.end)(null_mut());
                    done += 1;
                }
            });
        }
    });

    let core = host::open(the_host, &options(), start).unwrap();
    assert_eq!(force(core, PLAIN), Ok(42));
    assert_eq!(force(core, WILD), Err(1));
    let (class, text) = failure(core, 1);
    assert_eq!(class, class::DEAD);
    assert!(text.starts_with("error: invalid memory access at 0x1234, from the code at 0x"), "{text}");
    assert_eq!((force(core, PLAIN), force(core, QUICK)), (Err(1), Err(1)));
    assert_eq!(core.symbol.unwrap()(null_mut(), Text::new(b"abc")), 0);
    (core.end)(null_mut());
    let reason = host::open(the_host, &options(), start).err();
    assert_eq!(reason.as_deref(), Some("the core of this process has ended with an error"));
}
