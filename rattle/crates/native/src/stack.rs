//! A large stack for code that recurses.

use std::sync::{Arc, Mutex};
use std::thread::Builder;

/// Calls `f` on a new thread with a stack of `bytes`, or of the largest half, quarter and so on that the system gives.
///
/// Rattle sets the first thread's stack before `main`, from `ulimit -s`. If that is `unlimited`, an endless recursion there
/// takes all memory of the machine. So an evaluator has to run on a thread like this one.
pub fn with_stack<T: Send + 'static>(mut bytes: usize, f: impl FnOnce() -> T + Send + 'static) -> T {
    // A refused thread drops its closure, so `f` stays here until one runs.
    let f = Arc::new(Mutex::new(Some(f)));
    loop {
        let f = Arc::clone(&f);
        let body = move || {
            crate::fault::use_signal_stack();
            let f = f.lock().unwrap().take().unwrap();
            f()
        };
        match Builder::new().stack_size(bytes).spawn(body) {
            Ok(thread) => return thread.join().unwrap(),
            Err(error) if bytes <= 1 << 20 => {
                eprintln!("error: cannot start a thread: {error}");
                std::process::exit(1)
            }
            Err(_) => bytes /= 2,
        }
    }
}
