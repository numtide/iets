//! Sleep at a word of memory, and wake those that sleep there. For Linux only. A handler of a signal can wake, too.

use std::sync::atomic::AtomicU32;
use std::time::Duration;

/// Sleeps while the word has this value, but not longer than `most`. It can return early. Returns whether the time is over.
pub fn sleep(word: &AtomicU32, value: u32, most: Option<Duration>) -> bool {
    let most = most.map(|most| libc::timespec { tv_sec: most.as_secs() as i64, tv_nsec: most.subsec_nanos().into() });
    let most = most.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: the word and the time stay until the end of the call.
    let status = unsafe {
        libc::syscall(libc::SYS_futex, word.as_ptr(), libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG, value, most)
    };
    status != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ETIMEDOUT)
}

pub fn wake_all(word: &AtomicU32) {
    // SAFETY: the system does not read the word.
    unsafe { libc::syscall(libc::SYS_futex, word.as_ptr(), libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, i32::MAX) };
}
