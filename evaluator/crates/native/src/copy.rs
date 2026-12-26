//! A copy of this process that does a part of its work. All memory that the part needs goes back to the system at its end.

use std::io::{Error, PipeReader, PipeWriter, Read, Result, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};

pub enum Side {
    /// The process that called `start`.
    Original(Copy),
    /// The copy. It has only the thread that called `start`, and must end with `Answer::send`.
    Copy(Answer),
}

pub struct Copy {
    number: libc::pid_t,
    pipe: PipeReader,
}

pub struct Answer {
    pipe: PipeWriter,
}

static COUNT: AtomicUsize = AtomicUsize::new(0);

/// How many copies of this process gave an answer.
pub fn count() -> usize {
    COUNT.load(Ordering::Relaxed)
}

/// No other thread may hold a lock that the copy needs. The messages of the copy go to a file in memory.
pub fn start() -> Result<Side> {
    // SAFETY: the name has a zero at its end.
    let messages = match unsafe { libc::memfd_create(c"messages".as_ptr(), libc::MFD_CLOEXEC) } {
        ..0 => return Err(Error::last_os_error()),
        // SAFETY: nobody else has this number.
        number => unsafe { OwnedFd::from_raw_fd(number) },
    };
    let (reader, writer) = std::io::pipe()?;
    let here = std::process::id();
    // SAFETY: the caller has made sure that the locks are free.
    match unsafe { libc::fork() } {
        ..0 => Err(Error::last_os_error()),
        0 => {
            // SAFETY: these change only this process.
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
            let has_original = std::os::unix::process::parent_id() == here;
            if !has_original || unsafe { libc::dup2(messages.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
                end(false)
            }
            Ok(Side::Copy(Answer { pipe: writer }))
        }
        number => Ok(Side::Original(Copy { number, pipe: reader })),
    }
}

/// Ends the copy at once, without the functions that the original has registered for its own end.
fn end(is_good: bool) -> ! {
    // SAFETY: it does not return.
    unsafe { libc::_exit(i32::from(!is_good)) }
}

impl Copy {
    /// Waits for the end of the copy. `None` if it ended without an answer.
    pub fn answer(mut self) -> Option<Vec<u8>> {
        let mut text = Vec::new();
        let read = self.pipe.read_to_end(&mut text);
        if !ended_well(self.number) || read.is_err() {
            return None;
        }
        COUNT.fetch_add(1, Ordering::Relaxed);
        Some(text)
    }
}

fn ended_well(copy: libc::pid_t) -> bool {
    let mut status = 0;
    // SAFETY: `status` is a place for a number.
    while unsafe { libc::waitpid(copy, &mut status, 0) } < 0 {
        if Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return false;
        }
    }
    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
}

impl Answer {
    /// Whether something was written to the standard error of the copy. Nobody sees these messages.
    pub fn has_messages(&self) -> bool {
        // SAFETY: it changes only the place of the next message, which is the end already.
        unsafe { libc::lseek(libc::STDERR_FILENO, 0, libc::SEEK_END) != 0 }
    }

    pub fn send(mut self, text: &[u8]) -> ! {
        end(self.pipe.write_all(text).is_ok())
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
