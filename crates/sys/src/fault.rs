//! Turning a fault on a known address into a message and an exit.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Once, OnceLock};
use std::{mem, ptr};

pub use super::Fault;

static CLASSIFY: OnceLock<fn(usize) -> Option<Fault>> = OnceLock::new();

struct PrevHandler {
    handler: AtomicUsize,
    siginfo: AtomicBool,
}

impl PrevHandler {
    const fn new() -> Self {
        Self {
            handler: AtomicUsize::new(libc::SIG_DFL),
            siginfo: AtomicBool::new(false),
        }
    }
}

static PREV_SEGV: PrevHandler = PrevHandler::new();
static PREV_BUS: PrevHandler = PrevHandler::new();

fn prev_for(sig: i32) -> &'static PrevHandler {
    if sig == libc::SIGBUS {
        &PREV_BUS
    } else {
        &PREV_SEGV
    }
}

/// Replaces the runtime's fault handler. `classify` gets the faulting
/// address and runs inside the handler, so it must not lock or allocate.
/// A fault it declines chains to the previous handler (such as Wasmtime's
/// trap handler), or falls back to the default disposition.
pub fn install(classify: fn(usize) -> Option<Fault>) {
    static ONCE: Once = Once::new();
    let _ = CLASSIFY.set(classify);
    ONCE.call_once(set_handler);
}

fn set_handler() {
    // SAFETY: the documented use of `sigaction`, reading any prior handler
    // before installing ours so `on_fault` can chain to it without a race.
    unsafe {
        for sig in [libc::SIGSEGV, libc::SIGBUS] {
            let mut old: libc::sigaction = mem::zeroed();
            if libc::sigaction(sig, ptr::null(), &mut old) == 0 {
                let prev = prev_for(sig);
                prev.siginfo
                    .store(old.sa_flags & libc::SA_SIGINFO != 0, Ordering::Relaxed);
                prev.handler.store(old.sa_sigaction, Ordering::Release);
            }
            let mut sa: libc::sigaction = mem::zeroed();
            sa.sa_sigaction = on_fault as *const () as usize;
            sa.sa_flags = libc::SA_ONSTACK | libc::SA_SIGINFO;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, ptr::null_mut());
        }
    }
}

extern "C" fn on_fault(sig: i32, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid siginfo for SIGSEGV/SIGBUS.
    let addr = unsafe { (*info).si_addr() } as usize;
    if let Some(f) = CLASSIFY.get().and_then(|c| c(addr)) {
        // SAFETY: write, _exit and abort are async-signal-safe.
        unsafe {
            libc::write(2, f.message.as_ptr() as *const _, f.message.len());
            if f.abort {
                libc::abort();
            }
            libc::_exit(1);
        }
    }
    // not ours: chain to the prior handler, or restore the default disposition
    let prev = prev_for(sig);
    let handler = prev.handler.load(Ordering::Acquire);
    if handler == libc::SIG_IGN {
        return;
    }
    if handler != libc::SIG_DFL {
        if prev.siginfo.load(Ordering::Relaxed) {
            // SAFETY: `handler` was recorded from `sigaction` with `SA_SIGINFO` set.
            let f: extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) =
                unsafe { mem::transmute(handler) };
            f(sig, info, ctx);
        } else {
            // SAFETY: `handler` was recorded from `sigaction` without `SA_SIGINFO`.
            let f: extern "C" fn(i32) = unsafe { mem::transmute(handler) };
            f(sig);
        }
        return;
    }
    // SAFETY: restoring the default handler is the standard way to report a
    // fault we do not own.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
    }
}

/// This thread's alternate signal stack. The destructor turns `sigaltstack`
/// off before the memory goes.
struct AltStack {
    _mem: Box<[u8]>,
}

impl Drop for AltStack {
    fn drop(&mut self) {
        let ss = libc::stack_t {
            ss_sp: ptr::null_mut(),
            ss_flags: libc::SS_DISABLE,
            ss_size: 0,
        };
        // SAFETY: disables this thread's alternate stack; no handler can
        // run on it after this returns.
        unsafe { libc::sigaltstack(&ss, ptr::null_mut()) };
    }
}

thread_local! {
    static ALT_STACK: RefCell<Option<AltStack>> = const { RefCell::new(None) };
}

/// Gives this thread a stack to run the handler on, so a fault caused by an
/// exhausted stack can still be reported. It is separate from every fiber
/// stack, so it stays valid across a fiber switch.
#[inline(never)]
pub fn alt_stack() {
    const ALT: usize = 64 << 10;
    ALT_STACK.with(|a| {
        let mut a = a.borrow_mut();
        if a.is_some() {
            return;
        }
        let mut mem = vec![0u8; ALT].into_boxed_slice();
        let ss = libc::stack_t {
            ss_sp: mem.as_mut_ptr() as *mut _,
            ss_flags: 0,
            ss_size: ALT,
        };
        // SAFETY: the alternate stack lives in this thread's `ALT_STACK`
        // until the thread exits.
        unsafe { libc::sigaltstack(&ss, ptr::null_mut()) };
        *a = Some(AltStack { _mem: mem });
    });
}
