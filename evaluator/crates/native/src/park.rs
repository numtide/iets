//! Threads that sleep until another thread gives them a signal.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// One thread sleeps here. A signal that comes before the sleep is not lost.
#[repr(align(64))]
pub struct Parker {
    has_signal: Mutex<bool>,
    changed: Condvar,
}

impl Parker {
    pub const fn new() -> Parker {
        Parker { has_signal: Mutex::new(false), changed: Condvar::new() }
    }

    /// Returns after one call of `wake`.
    pub fn sleep(&self) {
        let has_signal = self.has_signal.lock().expect("no panic");
        *self.changed.wait_while(has_signal, |has_signal| !*has_signal).expect("no panic") = false;
    }

    /// As `sleep`, but at most for so long. True after a call of `wake`.
    pub fn sleep_for(&self, limit: Duration) -> bool {
        let has_signal = self.has_signal.lock().expect("no panic");
        let (mut has_signal, _) =
            self.changed.wait_timeout_while(has_signal, limit, |has_signal| !*has_signal).expect("no panic");
        std::mem::replace(&mut has_signal, false)
    }

    /// Forgets a signal that nobody waited for.
    pub fn clear(&self) {
        *self.has_signal.lock().expect("no panic") = false;
    }

    pub fn wake(&self) {
        *self.has_signal.lock().expect("no panic") = true;
        self.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_signal_is_lost() {
        let (here, there) = (Parker::new(), Parker::new());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..1000 {
                    there.sleep();
                    here.wake();
                }
            });
            for _ in 0..1000 {
                there.wake();
                here.sleep();
            }
        });
    }
}
