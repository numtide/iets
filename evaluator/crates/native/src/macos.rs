//! What macOS does in another way than Linux. The constants with the value 0 are for advice and flags that it does not have.

use std::ffi::c_void;
use std::io::{Error, Result};
use std::ptr::without_provenance_mut;
use std::time::Duration;

use libc::{MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED, MAP_NORESERVE, MAP_PRIVATE, PROT_READ, PROT_WRITE};

/// Where the system looks for the place of an area that can be anywhere. It gives low addresses if nobody asks for others, and
/// `Machine::limit` of a stack needs room below it: see `PULLED` in `depth.rs`.
pub const ANYWHERE: usize = 1 << 45;

/// The system takes the address as a hint then. `vm::reserve` compares it with the result.
pub const MAP_FIXED_NOREPLACE: i32 = 0;
pub const MAP_POPULATE: i32 = 0;
pub const MADV_DONTDUMP: i32 = 0;
pub const MADV_HUGEPAGE: i32 = 0;
pub const MADV_NOHUGEPAGE: i32 = 0;
pub const MADV_POPULATE_WRITE: i32 = 0;

/// New pages in the place of the old ones, in one step. No advice of this system makes zeros and gives the memory back. A guard
/// stays as it is.
///
/// # Safety
/// As for `vm::discard`.
pub unsafe fn discard(at: *const u8, bytes: usize) -> Result<()> {
    let end = at.addr() + bytes;
    let mut start = at.addr();
    while start < end {
        let (mut first, mut last) = (end, end);
        // The next pages that are no guard.
        let mut next = start;
        while next < end {
            let Some(part) = part_after(next) else { break };
            let is_guard = part.is_guard || part.start > next;
            if first == end && !is_guard {
                first = next;
            } else if first != end && is_guard {
                last = next;
                break;
            }
            next = if part.start > next { part.start } else { part.end };
        }
        if first < last {
            let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED;
            let place = without_provenance_mut(first);
            let got = unsafe { libc::mmap(place, last - first, PROT_READ | PROT_WRITE, flags, -1, 0) };
            if got == MAP_FAILED {
                return Err(Error::last_os_error());
            }
        }
        start = last;
    }
    Ok(())
}

struct Mapped {
    start: usize,
    end: usize,
    is_guard: bool,
}

/// Whether an access to this address is a fault.
#[cfg(test)]
pub fn is_guard(at: usize) -> bool {
    part_after(at).is_none_or(|part| part.start > at || part.is_guard)
}

/// The pages with one kind of access at this address, or the next ones after it.
fn part_after(at: usize) -> Option<Mapped> {
    unsafe extern "C" {
        fn mach_vm_region(
            task: libc::mach_port_t,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut i32,
            count: *mut u32,
            object: *mut libc::mach_port_t,
        ) -> i32;
    }
    /// `VM_REGION_BASIC_INFO_64` and `VM_REGION_BASIC_INFO_COUNT_64`. The first number is the protection.
    const BASIC: i32 = 9;
    let (mut start, mut size, mut object) = (at as u64, 0, 0);
    let mut info = [0; BASIC as usize];
    let mut count = BASIC as u32;
    // SAFETY: the call writes only these places.
    #[allow(deprecated)]
    let status = unsafe {
        mach_vm_region(libc::mach_task_self(), &mut start, &mut size, BASIC, info.as_mut_ptr(), &mut count, &mut object)
    };
    (status == libc::KERN_SUCCESS).then_some(Mapped {
        start: start as usize,
        end: (start + size) as usize,
        is_guard: info[0] & (PROT_READ | PROT_WRITE) == 0,
    })
}

/// The bytes of this process in the memory, and those that are not of files. The second number has compressed pages, too.
pub fn used_memory() -> Option<[usize; 2]> {
    // SAFETY: numbers, and the call writes only this place.
    unsafe {
        let mut usage: libc::rusage_info_v4 = std::mem::zeroed();
        let status = libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V4, (&raw mut usage).cast());
        (status == 0).then_some([usage.ri_resident_size as usize, usage.ri_phys_footprint as usize])
    }
}

/// The processor time that a thread of this process has used outside of the system, and in it.
pub fn time_of(thread: libc::pthread_t) -> Option<[Duration; 2]> {
    // SAFETY: numbers, and the call writes only this place.
    unsafe {
        let mut about: libc::thread_basic_info = std::mem::zeroed();
        let mut size = libc::THREAD_BASIC_INFO_COUNT;
        let port = libc::pthread_mach_thread_np(thread);
        let status = libc::thread_info(port, libc::THREAD_BASIC_INFO as u32, (&raw mut about).cast(), &mut size);
        let time = |time: libc::time_value_t| Duration::new(time.seconds as u64, time.microseconds as u32 * 1000);
        (status == libc::KERN_SUCCESS).then(|| [time(about.user_time), time(about.system_time)])
    }
}

/// What a handler of a signal can change: where the thread goes on after it.
///
/// # Safety
/// The context is that of a handler that runs, and the thread can go on at `code` with this argument.
pub unsafe fn go_on_at(
    context: *mut libc::ucontext_t,
    code: unsafe extern "C" fn(*mut c_void) -> !,
    argument: *mut c_void,
) {
    // SAFETY: see above.
    let registers = unsafe { &mut (*(*context).uc_mcontext).__ss };
    registers.__pc = code as usize as u64;
    registers.__x[0] = argument.addr() as u64;
}

/// The pointers to the stack and to the code, and whether a call of the system made the signal. The numbers in `siginfo_t` are the
/// same for a fault and for a signal that somebody sent.
///
/// # Safety
/// The context is that of a handler that runs.
pub unsafe fn registers(context: *const libc::ucontext_t) -> (usize, usize, bool) {
    /// The kind of an exception that is no fault: the instruction SVC.
    const CALL: u32 = 0x15;
    // SAFETY: see above.
    let all = unsafe { &*(*context).uc_mcontext };
    (all.__ss.__sp as usize, all.__ss.__pc as usize, all.__es.__esr >> 26 == CALL)
}

pub mod cxx;

/// See `futex.rs`.
pub mod futex {
    use std::ffi::{CStr, c_void};
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    type Wait = unsafe extern "C" fn(*mut c_void, u64, usize, u32) -> i32;
    type WaitFor = unsafe extern "C" fn(*mut c_void, u64, usize, u32, u32, u64) -> i32;
    type Wake = unsafe extern "C" fn(*mut c_void, usize, u32) -> i32;

    struct Calls {
        wait: Wait,
        wait_for: WaitFor,
        wake: Wake,
    }

    /// The system has these functions since version 14.4.
    fn calls() -> Option<&'static Calls> {
        static CALLS: OnceLock<Option<Calls>> = OnceLock::new();
        let find = |name: &CStr| {
            // SAFETY: the name has a zero at its end.
            let place = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
            (!place.is_null()).then_some(place)
        };
        let all = || {
            // SAFETY: the types are those of `os/os_sync_wait_on_address.h`.
            unsafe {
                Some(Calls {
                    wait: std::mem::transmute::<*mut c_void, Wait>(find(c"os_sync_wait_on_address")?),
                    wait_for: std::mem::transmute::<*mut c_void, WaitFor>(find(
                        c"os_sync_wait_on_address_with_timeout",
                    )?),
                    wake: std::mem::transmute::<*mut c_void, Wake>(find(c"os_sync_wake_by_address_all")?),
                })
            }
        };
        CALLS.get_or_init(all).as_ref()
    }

    pub fn sleep(word: &AtomicU32, value: u32, most: Option<Duration>) -> bool {
        let Some(calls) = calls() else {
            let pause = Duration::from_micros(200);
            std::thread::sleep(most.map_or(pause, |most| most.min(pause)));
            return most.is_some_and(|most| most <= pause);
        };
        let at = word.as_ptr().cast();
        // SAFETY: the word stays until the end of the call.
        let status = unsafe {
            match most {
                None => (calls.wait)(at, value.into(), 4, libc::OS_SYNC_WAIT_ON_ADDRESS_NONE),
                Some(most) => (calls.wait_for)(
                    at,
                    value.into(),
                    4,
                    libc::OS_SYNC_WAIT_ON_ADDRESS_NONE,
                    libc::OS_CLOCK_MACH_ABSOLUTE_TIME,
                    (most.as_nanos() as u64).max(1),
                ),
            }
        };
        status < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ETIMEDOUT)
    }

    pub fn wake_all(word: &AtomicU32) {
        if let Some(calls) = calls() {
            // SAFETY: the system does not read the word.
            unsafe { (calls.wake)(word.as_ptr().cast(), 4, libc::OS_SYNC_WAKE_BY_ADDRESS_NONE) };
        }
    }
}

/// See `near.rs`. A thread cannot choose its processors here.
pub mod near {
    #[derive(Clone, Copy, Debug)]
    pub struct Processors {
        pub count: usize,
    }

    impl Processors {
        pub fn near() -> Option<Processors> {
            None
        }

        pub fn stay(&self) {}
    }
}

/// See `copy.rs`. There are no copies here: they need a file in memory, and an end together with the original.
pub mod copy {
    use std::convert::Infallible;
    use std::io::{ErrorKind, Result};

    pub enum Side {
        Original(Copy),
        Copy(Answer),
    }

    pub struct Copy(Infallible);

    pub struct Answer(Infallible);

    pub fn count() -> usize {
        0
    }

    pub fn start() -> Result<Side> {
        Err(ErrorKind::Unsupported.into())
    }

    impl Copy {
        pub fn answer(self) -> Option<Vec<u8>> {
            match self.0 {}
        }
    }

    impl Answer {
        pub fn has_messages(&self) -> bool {
            match self.0 {}
        }

        pub fn send(self, _text: &[u8]) -> ! {
            match self.0 {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use std::time::Instant;

    #[test]
    fn a_thread_sleeps_until_the_word_changes() {
        static WORD: AtomicU32 = AtomicU32::new(0);
        let start = Instant::now();
        assert!(!futex::sleep(&WORD, 1, None), "another value");
        while !futex::sleep(&WORD, 0, Some(Duration::from_millis(20))) {}
        assert!(start.elapsed() >= Duration::from_millis(15));
        let thread = std::thread::spawn(|| {
            while WORD.load(SeqCst) == 0 {
                futex::sleep(&WORD, 0, None);
            }
        });
        std::thread::sleep(Duration::from_millis(20));
        WORD.store(1, SeqCst);
        futex::wake_all(&WORD);
        thread.join().unwrap();
    }

    #[test]
    fn a_guard_stays() {
        const STEP: usize = 1 << 20;
        let area = vm::reserve(0, 5 * STEP, vm::SMALL_PAGES).unwrap();
        let guard = |number: usize| unsafe { vm::protect(area.add(number * STEP), STEP) }.unwrap();
        let parts = |bytes: usize| {
            let (mut found, mut next) = (Vec::new(), area.addr());
            while next < area.addr() + bytes {
                let part = part_after(next).unwrap();
                if part.is_guard {
                    found.push((part.start - area.addr()) / STEP);
                }
                next = part.end;
            }
            found
        };
        guard(1);
        guard(4);
        for number in [0, 2, 3] {
            unsafe { area.add(number * STEP + 9).write(7) };
        }
        unsafe { vm::discard(area, 5 * STEP) }.unwrap();
        assert_eq!(parts(5 * STEP), [1, 4]);
        for number in [0, 2, 3] {
            unsafe {
                assert_eq!(area.add(number * STEP + 9).replace(7), 0);
            }
        }
        unsafe { vm::discard(area.add(2 * STEP), STEP) }.unwrap();
        assert_eq!([0, 2, 3].map(|number| unsafe { area.add(number * STEP + 9).read() }), [7, 0, 7]);
        unsafe { vm::release(area, 5 * STEP) };
    }

    #[test]
    fn numbers_of_the_system() {
        let [before, own] = used_memory().unwrap();
        let bytes = std::hint::black_box(vec![1u8; 64 << 20]);
        let [after, own_after] = used_memory().unwrap();
        assert!(after - before > bytes.len() / 2 && own_after - own > bytes.len() / 2, "{before} {after}");
        // SAFETY: it only returns the thread.
        let thread = unsafe { libc::pthread_self() };
        let [used, _] = time_of(thread).unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(30) {}
        assert!(time_of(thread).unwrap()[0] - used > Duration::from_millis(5));
    }
}

/// The processors of the first kind, if there are two kinds. All threads wait for the slowest one at a collection, so a program with
/// the slow processors of an M4 needs more time.
pub fn fast_processors() -> Option<usize> {
    let (mut count, mut size) = (0i32, size_of::<i32>());
    // SAFETY: the name ends with a zero, and the number has the size that the call gets.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel0.logicalcpu".as_ptr(),
            (&raw mut count).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && count > 0).then_some(count as usize)
}
