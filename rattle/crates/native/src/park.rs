//! Threads that sleep until another thread gives them a signal.

use std::sync::atomic::{AtomicU32, Ordering};

unsafe extern "C" {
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

    pub fn wake(&self) {
        self.0.store(1, Ordering::SeqCst);
        unsafe { native_wake(&self.0) }
    }
}
