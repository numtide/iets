//! A text and an exit code for a process that runs out of a stack or a region.
//!
//! In a process of another owner, such a fault ends only the evaluator. See `host`.

use std::cell::{Cell, OnceCell, UnsafeCell};
use std::ffi::c_void;
use std::io::Write;
use std::mem::MaybeUninit;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering::Relaxed, Ordering::SeqCst};

use libc::{SIGABRT, SIGBUS, SIGILL, SIGSEGV, siginfo_t};

use crate::{host, vm};

const STACK_TEXT: &str = "error: stack overflow (possible infinite recursion)\n";
const FILE_TEXT: &str = "error: a file that the evaluator uses became shorter, or its disk has an error\n";
const PANIC_TEXT: &str = "error: panic\n";
const NO_STACK_TEXT: &str = "error: no memory for the stack of a handler\n";

/// How far from the end of its stack a function can fault.
const STACK_GUARD: usize = 1 << 20;

struct Guard {
    at: usize,
    bytes: usize,
    text: &'static str,
}

static GUARDS: [OnceLock<Guard>; 8] = [const { OnceLock::new() }; 8];
static EXIT_CODE: AtomicI32 = AtomicI32::new(1);
static HAS_HOST: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Whether this thread runs code of the evaluator. Another fault is for the handler that was there before.
    static IS_OWN: Cell<bool> = const { Cell::new(false) };
}

/// A panic and `abort` end in the last two.
const FAULTS: [i32; 4] = [SIGSEGV, SIGBUS, SIGILL, SIGABRT];

/// The handlers that were there before.
struct Before(UnsafeCell<[MaybeUninit<libc::sigaction>; FAULTS.len()]>);

// SAFETY: `catch_for_host` writes a place before the handler exists that reads it.
unsafe impl Sync for Before {}

static BEFORE: Before = Before(UnsafeCell::new([MaybeUninit::uninit(); FAULTS.len()]));

/// The threads of the next evaluator use the same ones again.
static STACKS: [AtomicPtr<u8>; 64] = [const { AtomicPtr::new(null_mut()) }; 64];
static STACK_COUNT: AtomicUsize = AtomicUsize::new(0);
const SIGNAL_STACK: usize = 64 << 10;

/// From now on, a stack overflow or an access to a guard prints a text and ends the process with `code`.
/// Any other bad access prints its address, and then ends by its signal.
pub fn catch(code: i32) {
    EXIT_CODE.store(code, Relaxed);
    use_signal_stack();
    install(SIGSEGV);
    install(SIGBUS);
}

/// The same in a process of another owner.
pub(crate) fn catch_for_host() {
    for (i, number) in FAULTS.into_iter().enumerate() {
        // SAFETY: only the old handler is read, and the place is there. Nobody uses it before `install`.
        unsafe { libc::sigaction(number, null(), BEFORE.0.get().cast::<libc::sigaction>().add(i)) };
    }
    HAS_HOST.store(true, SeqCst);
    FAULTS.into_iter().for_each(install);
}

/// Gives the signals back to the host, but not those for which it has another handler now.
pub(crate) fn uncatch() {
    for (i, number) in FAULTS.into_iter().enumerate() {
        // SAFETY: a `sigaction` of zeros is valid, and `catch_for_host` has filled the place.
        unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(number, null(), &mut now);
            if now.sa_sigaction == on_fault as Handler as usize {
                libc::sigaction(number, BEFORE.0.get().cast::<libc::sigaction>().add(i), null_mut());
            }
        }
    }
    HAS_HOST.store(false, SeqCst);
    STACK_COUNT.store(0, SeqCst);
}

type Handler = extern "C" fn(i32, *const siginfo_t, *mut c_void);

fn install(number: i32) {
    let handler: Handler = on_fault;
    // SAFETY: a `sigaction` of zeros is valid, and the handler has the arguments that `SA_SIGINFO` gives.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        libc::sigaction(number, &action, null_mut());
    }
}

/// Lets the handlers run when this thread's stack is full. `catch` does it for its own thread. A thread that a handler stops
/// for ever needs a stack of its own.
pub fn use_signal_stack() {
    set_own(true);
    if cfg!(miri) {
        // It has no signals.
        return;
    }
    set_signal_stack(signal_stack());
    if HAS_HOST.load(SeqCst) {
        // The other signals are for the threads of the host.
        change_mask(libc::SIG_BLOCK, |set| {
            unsafe { libc::sigfillset(set) };
            FAULTS.into_iter().for_each(|number| _ = unsafe { libc::sigdelset(set, number) });
        });
    }
}

/// For a thread of the host that runs the evaluator, which can fill its stack: the handler needs another one there. Most hosts
/// have one for each thread already.
pub(crate) fn lend_signal_stack() {
    struct Lent(*mut u8);
    impl Drop for Lent {
        fn drop(&mut self) {
            let none = libc::stack_t { ss_sp: null_mut(), ss_flags: libc::SS_DISABLE, ss_size: 0 };
            // SAFETY: the thread ends, and only its handlers use the stack.
            unsafe {
                libc::sigaltstack(&none, null_mut());
                vm::end_area(self.0.wrapping_sub(vm::PAGE), vm::PAGE + SIGNAL_STACK);
            }
        }
    }
    thread_local! {
        static LENT: OnceCell<Option<Lent>> = const { OnceCell::new() };
    }
    LENT.with(|lent| {
        lent.get_or_init(|| {
            // SAFETY: a `stack_t` of zeros is valid, and the call only writes to it.
            let now = unsafe {
                let mut now: libc::stack_t = std::mem::zeroed();
                libc::sigaltstack(null(), &mut now);
                now
            };
            let has_none = now.ss_flags & libc::SS_DISABLE != 0;
            has_none.then(|| {
                let stack = new_signal_stack();
                set_signal_stack(stack);
                Lent(stack)
            })
        });
    });
}

fn set_signal_stack(stack: *mut u8) {
    let stack = libc::stack_t { ss_sp: stack.cast(), ss_flags: 0, ss_size: SIGNAL_STACK };
    // SAFETY: the stack stays as long as the thread.
    unsafe { libc::sigaltstack(&stack, null_mut()) };
}

fn signal_stack() -> *mut u8 {
    let place = STACKS.get(STACK_COUNT.fetch_add(1, Relaxed));
    let known = place.map_or(null_mut(), |place| place.load(SeqCst));
    if !known.is_null() {
        return known;
    }
    let stack = new_signal_stack();
    if let Some(place) = place {
        place.store(stack, SeqCst);
    }
    stack
}

/// Not from the allocator: its first memory can lie where the heap of the evaluator has to be.
fn new_signal_stack() -> *mut u8 {
    let area = vm::area(vm::PAGE + SIGNAL_STACK);
    // SAFETY: nobody uses the area yet. Without this page, a handler with a full stack writes to what lies below.
    if area.is_null() || unsafe { vm::protect(area, vm::PAGE) }.is_err() {
        end(NO_STACK_TEXT)
    }
    area.wrapping_add(vm::PAGE)
}

fn change_mask(how: i32, fill: impl FnOnce(&mut libc::sigset_t)) {
    // SAFETY: a set of zeros is valid.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        fill(&mut set);
        libc::pthread_sigmask(how, &set, null_mut());
    }
}

/// A handler that does not return leaves its signal blocked.
pub(crate) fn unblock() {
    change_mask(libc::SIG_UNBLOCK, |set| {
        unsafe { libc::sigemptyset(set) };
        FAULTS.into_iter().for_each(|number| _ = unsafe { libc::sigaddset(set, number) });
    });
}

/// Says whether this thread runs code of the evaluator from now on. Returns what it was before.
#[inline]
pub(crate) fn set_own(is_own: bool) -> bool {
    IS_OWN.replace(is_own)
}

pub(crate) fn is_own() -> bool {
    IS_OWN.get()
}

/// Makes these pages a guard: an access ends the process with `text`. There is room for 8.
/// Call it before other threads start.
///
/// # Safety
/// They are the caller's region, and nobody needs what they hold.
pub unsafe fn guard(at: *const u8, bytes: usize, text: &'static str) -> std::io::Result<()> {
    unsafe { vm::protect(at, bytes)? };
    let is_free = |place: &OnceLock<Guard>| place.set(Guard { at: at.addr(), bytes, text }).is_ok();
    assert!(GUARDS.iter().any(is_free), "too many guards");
    Ok(())
}

/// A signal that `on_fault` gets, for a thread of this process.
pub(crate) const WAKER: i32 = SIGBUS;
/// `pthread_kill` gives this code.
const SI_TKILL: i32 = -6;

/// Ends the evaluator. Without a host, this ends the process.
pub fn end(text: &str) -> ! {
    if HAS_HOST.load(SeqCst) {
        host::on_end(text)
    }
    write(text.as_bytes());
    // SAFETY: it does not return.
    unsafe { libc::_exit(EXIT_CODE.load(Relaxed)) }
}

/// The same if an evaluator with one thread can perhaps go on.
pub fn end_to_begin_in_order(text: &str) -> ! {
    if HAS_HOST.load(SeqCst) {
        host::on_end_to_begin_in_order(text)
    }
    end(text)
}

/// The same for a fault of the evaluator, which is not a limit. The host works on without a word, so this writes a line.
pub fn end_by_fault(text: &str) -> ! {
    if HAS_HOST.load(SeqCst) {
        host::on_fault(text)
    }
    end(text)
}

/// No allocator: a handler of a signal can call it.
pub(crate) fn report(text: &str) {
    let text = text.strip_prefix("error: ").unwrap_or(text).trim_end();
    let bytes = b"warning: a fault ended the fast evaluator: ".iter().chain(text.as_bytes());
    let mut line = [b'\n'; 512];
    let most = line.len() - 1;
    let size =
        line[..most].iter_mut().zip(bytes).map(|(to, &byte)| *to = if byte == b'\n' { b' ' } else { byte }).count();
    write(&line[..=size]);
}

fn write(text: &[u8]) {
    // SAFETY: the bytes are there. Nobody can use an error.
    unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
}

/// Whether another process has sent the signal. Then it says nothing about this thread, and it does not come again.
fn is_from_outside(info: *const siginfo_t) -> bool {
    // SAFETY: the system gives it to a handler with `SA_SIGINFO`, and a signal of a process has the process.
    unsafe { (*info).si_code <= 0 && (*info).si_pid() != libc::getpid() }
}

fn end_by_signal(number: i32) {
    // SAFETY: a handler can call both. The signal waits until the handler returns.
    unsafe {
        libc::signal(number, libc::SIG_DFL);
        libc::raise(number);
    }
}

/// Only what a handler of a signal can do: no allocator and no lock.
extern "C" fn on_fault(number: i32, info: *const siginfo_t, context: *mut c_void) {
    let has_host = HAS_HOST.load(SeqCst);
    // SAFETY: the system gives it to a handler with `SA_SIGINFO`.
    if has_host && number == WAKER && unsafe { (*info).si_code } == SI_TKILL && host::is_waker(is_own()) {
        return;
    }
    if has_host && (!is_own() || is_from_outside(info)) {
        return pass_on(number, info, context);
    }
    if is_from_outside(info) {
        return end_by_signal(number);
    }
    if number == SIGILL || number == SIGABRT {
        end_by_fault(PANIC_TEXT)
    }
    // SAFETY: the system gives both to a handler with `SA_SIGINFO`.
    let (at, (stack, code)) = unsafe { ((*info).si_addr().addr(), registers(context.cast())) };
    let guards = GUARDS.iter().map_while(OnceLock::get);
    if let Some(guard) = guards.into_iter().find(|guard| at.wrapping_sub(guard.at) < guard.bytes) {
        end(guard.text)
    }
    if at.wrapping_sub(stack.wrapping_sub(STACK_GUARD)) < 2 * STACK_GUARD {
        end(STACK_TEXT)
    }
    if number == SIGBUS {
        end(FILE_TEXT)
    }
    let mut room = [0; 128];
    let mut rest = &mut room[..];
    let _ = writeln!(rest, "error: invalid memory access at {at:#x}, from the code at {code:#x}");
    let left = rest.len();
    let text = str::from_utf8(&room[..room.len() - left]).unwrap_or_default();
    if has_host {
        end_by_fault(text)
    }
    write(text.as_bytes());
    // The access runs again, and then ends the process.
    unsafe { libc::signal(number, libc::SIG_DFL) };
}

/// Calls the handler of the host.
fn pass_on(number: i32, info: *const siginfo_t, context: *mut c_void) {
    let Some(i) = FAULTS.iter().position(|&fault| fault == number) else { return };
    // SAFETY: `catch_for_host` has filled the place, and the system has given these arguments. The type of the handler
    // depends on SA_SIGINFO.
    unsafe {
        let old = (*BEFORE.0.get())[i].assume_init_ref();
        match old.sa_sigaction {
            libc::SIG_IGN if is_from_outside(info) => {}
            libc::SIG_DFL if is_from_outside(info) => end_by_signal(number),
            libc::SIG_DFL | libc::SIG_IGN => _ = libc::signal(number, libc::SIG_DFL),
            handler if old.sa_flags & libc::SA_SIGINFO != 0 => {
                std::mem::transmute::<usize, Handler>(handler)(number, info, context)
            }
            handler => std::mem::transmute::<usize, extern "C" fn(i32)>(handler)(number),
        }
    }
}

/// The pointers to the stack and to the code of the thread that has the fault.
///
/// # Safety
/// The context is that of a handler that runs.
#[cfg(target_arch = "x86_64")]
unsafe fn registers(context: *const libc::ucontext_t) -> (usize, usize) {
    let registers = unsafe { &(*context).uc_mcontext.gregs };
    (registers[libc::REG_RSP as usize] as usize, registers[libc::REG_RIP as usize] as usize)
}

/// # Safety
/// As above.
#[cfg(target_arch = "aarch64")]
unsafe fn registers(context: *const libc::ucontext_t) -> (usize, usize) {
    let registers = unsafe { &(*context).uc_mcontext };
    (registers.sp as usize, registers.pc as usize)
}

#[cfg(test)]
mod tests {
    /// A handler with a full stack must not write to what lies below.
    #[test]
    fn a_signal_stack_has_a_guard() {
        super::use_signal_stack();
        // SAFETY: a `stack_t` of zeros is valid, and this only reads.
        let stack = unsafe {
            let mut stack: libc::stack_t = std::mem::zeroed();
            libc::sigaltstack(std::ptr::null(), &mut stack);
            stack.ss_sp.addr()
        };
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        assert!(maps.lines().any(|line| line.contains(&format!("-{stack:x} ---p"))), "{stack:x}\n{maps}");
    }
}
