//! A copy of this process that does a part of its work. All memory that the part needs goes back to the system at its end.

use std::fs::File;
use std::io::{Error, Read, Result};
use std::os::fd::{FromRawFd, IntoRawFd};
use std::sync::atomic::{AtomicUsize, Ordering};

unsafe extern "C" {
    fn native_copy(end: &mut i32) -> i64;
    fn native_copy_has_messages() -> i32;
    fn native_copy_answer(end: i32, text: *const u8, length: usize) -> !;
    fn native_copy_is_good(copy: i64) -> i32;
}

pub enum Side {
    /// The process that called `start`.
    Original(Copy),
    /// The copy. It has only the thread that called `start`, and must end with `Answer::send`.
    Copy(Answer),
}

pub struct Copy {
    number: i64,
    pipe: File,
}

pub struct Answer {
    pipe: File,
}

static COUNT: AtomicUsize = AtomicUsize::new(0);

/// How many copies of this process gave an answer.
pub fn count() -> usize {
    COUNT.load(Ordering::Relaxed)
}

/// No other thread may hold a lock that the copy needs.
pub fn start() -> Result<Side> {
    let mut end = 0;
    let number = unsafe { native_copy(&mut end) };
    if number < 0 {
        return Err(Error::from_raw_os_error(-number as i32));
    }
    let pipe = unsafe { File::from_raw_fd(end) };
    Ok(if number == 0 { Side::Copy(Answer { pipe }) } else { Side::Original(Copy { number, pipe }) })
}

impl Copy {
    /// Waits for the end of the copy. `None` if it ended without an answer.
    pub fn answer(mut self) -> Option<Vec<u8>> {
        let mut text = Vec::new();
        let read = self.pipe.read_to_end(&mut text);
        let is_good = unsafe { native_copy_is_good(self.number) } != 0;
        if !is_good || read.is_err() {
            return None;
        }
        COUNT.fetch_add(1, Ordering::Relaxed);
        Some(text)
    }
}

impl Answer {
    /// Whether something was written to the standard error of the copy. Nobody sees these messages.
    pub fn has_messages(&self) -> bool {
        unsafe { native_copy_has_messages() != 0 }
    }

    pub fn send(self, text: &[u8]) -> ! {
        unsafe { native_copy_answer(self.pipe.into_raw_fd(), text.as_ptr(), text.len()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_sends_an_answer_or_nothing() {
        let state = vec![7u8; 100_000];
        for is_good in [true, false] {
            match start().unwrap() {
                Side::Copy(answer) if is_good => answer.send(&state),
                Side::Copy(_) => std::process::exit(1),
                Side::Original(copy) => assert_eq!(copy.answer(), is_good.then(|| state.clone())),
            }
        }
        assert_eq!(count(), 1);
    }
}
