//! Threads that sleep until another thread gives them a signal.

use std::ffi::c_long;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

unsafe extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn native_sleep(word: *const AtomicU32, value: u32);
    fn native_wake(word: *const AtomicU32);
}

/// One thread sleeps here. A signal that comes before the sleep is not lost.
#[repr(align(64))]
pub struct Parker(AtomicU32);

impl Parker {
    pub const fn new() -> Parker {
        Parker(AtomicU32::new(0))
    }

    /// Returns after one call of `wake`.
    pub fn sleep(&self) {
        while self.0.swap(0, Ordering::SeqCst) == 0 {
            unsafe { native_sleep(&self.0, 0) }
        }
    }

    /// As `sleep`, but at most for so long. True after a call of `wake`. It can return early.
    pub fn sleep_for(&self, limit: Duration) -> bool {
        const FUTEX: c_long = if cfg!(target_arch = "aarch64") { 98 } else { 202 };
        const WAIT_PRIVATE: c_long = 128;
        if self.0.swap(0, Ordering::SeqCst) != 0 {
            return true;
        }
        let time = [limit.as_secs() as c_long, limit.subsec_nanos() as c_long];
        // SAFETY: the kernel only reads both places during the call.
        unsafe { syscall(FUTEX, self.0.as_ptr(), WAIT_PRIVATE, 0 as c_long, time.as_ptr(), 0 as c_long, 0 as c_long) };
        self.0.swap(0, Ordering::SeqCst) != 0
    }

    /// Forgets a signal that nobody waited for.
    pub fn clear(&self) {
        self.0.store(0, Ordering::SeqCst);
    }

    pub fn wake(&self) {
        self.0.store(1, Ordering::SeqCst);
        unsafe { native_wake(&self.0) }
    }
}
