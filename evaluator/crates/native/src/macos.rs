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
    rights: i32,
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
        rights: info[0],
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

/// The pointers to the stack and to the code.
///
/// # Safety
/// The context is that of a handler that runs.
pub unsafe fn registers(context: *const libc::ucontext_t) -> (usize, usize) {
    // SAFETY: see above.
    let all = unsafe { &(*(*context).uc_mcontext).__ss };
    (all.__sp as usize, all.__pc as usize)
}

/// Whether somebody sent this signal, and it is not for what the thread did. The numbers in `siginfo_t` are the same in both cases. For
/// a signal that somebody sent, the registers of an exception are those of the last one after which the thread went on: a call of the
/// system, the first use of a page, or one that no manual names (0x3f). The address can be 0 then.
///
/// # Safety
/// The context is that of a handler that runs.
pub unsafe fn is_sent(number: i32, context: *const libc::ucontext_t) -> bool {
    const UNKNOWN: u32 = 0;
    const NO_TARGET: u32 = 0x0d;
    const BAD_STATE: u32 = 0x0e;
    const BAD_SIGN: u32 = 0x1c;
    const CODE: u32 = 0x20;
    const CROOKED_CODE: u32 = 0x22;
    const DATA: u32 = 0x24;
    const CROOKED_STACK: u32 = 0x26;
    const BREAK: u32 = 0x3c;
    const IS_WRITE: u32 = 1 << 6;
    const IS_CROOKED: u32 = 0x21;
    // SAFETY: see above.
    let (about, registers) = unsafe { (&(*(*context).uc_mcontext).__es, &(*(*context).uc_mcontext).__ss) };
    let (kind, at) = (about.__esr >> 26, about.__far as usize);
    match kind {
        CODE | DATA if !matches!(number, libc::SIGSEGV | libc::SIGBUS) => true,
        CODE => at != registers.__pc as usize || right_at(at) & libc::PROT_EXEC != 0,
        DATA if about.__esr & 0x3f == IS_CROOKED => false,
        DATA => {
            // SAFETY: the thread can run this instruction, so it can read it.
            let code = unsafe { std::ptr::with_exposed_provenance::<u32>(registers.__pc as usize).read_volatile() };
            !can_use(code, registers, at)
                || can_read(at) && (about.__esr & IS_WRITE == 0 || right_at(at) & PROT_WRITE != 0)
        }
        UNKNOWN => number != libc::SIGILL,
        BREAK => number != libc::SIGTRAP,
        NO_TARGET | BAD_STATE | BAD_SIGN | CROOKED_CODE | CROOKED_STACK => false,
        _ => true,
    }
}

/// Whether an instruction reads or writes near an address.
fn can_use(code: u32, registers: &libc::__darwin_arm_thread_state64, at: usize) -> bool {
    const NEAR: usize = 1 << 17;
    let register = |number: u32| match number & 31 {
        number @ 0..29 => registers.__x[number as usize] as usize,
        29 => registers.__fp as usize,
        30 => registers.__lr as usize,
        _ => registers.__sp as usize,
    };
    let is_near = |place: usize| place.wrapping_sub(at).wrapping_add(NEAR) < 2 * NEAR;
    let base = register(code >> 5);
    if code & 0xffff_ffe0 == 0xd50b_7420 {
        // DC ZVA, for zeros.
        return is_near(register(code));
    }
    if code & 0x3f20_0c00 == 0x1900_0400 {
        // A part of a copy, or of zeros.
        return is_near(register(code)) || is_near(register(code >> 16));
    }
    if code & 0x3b20_0c00 == 0x3820_0800 {
        // With a second register: all of it, or 32 bits with a sign or without one.
        let index = match (code >> 16 & 31, code >> 13 & 7) {
            (31, _) => 0,
            (number, 2) => register(number) as u32 as usize,
            (number, 6) => register(number) as i32 as usize,
            (number, _) => register(number),
        };
        return (0..5).any(|shift| is_near(base.wrapping_add(index << shift)));
    }
    code & 0x0a00_0000 == 0x0800_0000 && is_near(base)
}

fn right_at(at: usize) -> i32 {
    part_after(at).filter(|part| part.start <= at).map_or(0, |part| part.rights)
}

/// It asks the system, because a page after the end of a file looks as the others.
fn can_read(at: usize) -> bool {
    unsafe extern "C" {
        fn mach_vm_read_overwrite(task: libc::mach_port_t, from: u64, size: u64, to: u64, got: *mut u64) -> i32;
    }
    let (mut byte, mut got) = (0u8, 0);
    // SAFETY: the call writes only these places.
    #[allow(deprecated)]
    let status = unsafe {
        mach_vm_read_overwrite(libc::mach_task_self(), at as u64, 1, (&raw mut byte).addr() as u64, &mut got)
    };
    status == libc::KERN_SUCCESS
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

    /// The first signal comes in a loop after the first use of a page, and the others are faults.
    #[test]
    fn who_made_a_signal() {
        static ANSWERS: [AtomicU32; 7] = [const { AtomicU32::new(0) }; 7];
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        static IS_READY: AtomicU32 = AtomicU32::new(0);
        extern "C" fn answer(number: i32, _: *const libc::siginfo_t, context: *mut c_void) {
            // SAFETY: a handler that runs. The thread goes on after the instruction that has the fault.
            unsafe {
                let context = context.cast::<libc::ucontext_t>();
                let is_sent = is_sent(number, context);
                let number = NUMBER.load(SeqCst);
                ANSWERS[number as usize].store(1 + is_sent as u32, SeqCst);
                if number != 0 {
                    (*(*context).uc_mcontext).__ss.__pc += 4;
                }
            }
        }
        let numbers = [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGTRAP];
        let before = numbers.map(|number| unsafe {
            let (mut new, mut old): (libc::sigaction, libc::sigaction) = (std::mem::zeroed(), std::mem::zeroed());
            new.sa_sigaction = answer as extern "C" fn(i32, *const libc::siginfo_t, *mut c_void) as usize;
            new.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(number, &new, &mut old);
            old
        });
        for number in numbers.repeat(100) {
            for right in [PROT_READ, PROT_READ | PROT_WRITE] {
                let area = vm::reserve(0, 64 << 10, vm::SMALL_PAGES).unwrap().expose_provenance();
                NUMBER.store(0, SeqCst);
                ANSWERS[0].store(0, SeqCst);
                IS_READY.store(0, SeqCst);
                let thread = std::thread::spawn(move || {
                    let at = std::ptr::with_exposed_provenance_mut::<u8>(area);
                    // SAFETY: the area is new.
                    unsafe {
                        if right == PROT_READ { _ = at.read_volatile() } else { at.write_volatile(1) }
                    }
                    IS_READY.store(1, SeqCst);
                    while ANSWERS[0].load(SeqCst) == 0 {
                        std::hint::spin_loop();
                    }
                });
                while IS_READY.load(SeqCst) == 0 {
                    std::hint::spin_loop();
                }
                unsafe { libc::pthread_kill(std::os::unix::thread::JoinHandleExt::as_pthread_t(&thread), number) };
                thread.join().unwrap();
                unsafe { vm::release(std::ptr::with_exposed_provenance_mut(area), 64 << 10) };
                assert_eq!(ANSWERS[0].load(SeqCst), 2, "signal {number}, after an access with {right}");
            }
        }
        let area = vm::reserve(0, 64 << 10, vm::SMALL_PAGES).unwrap();
        unsafe { vm::protect(area, 64 << 10) }.unwrap();
        let code = who_made_a_signal as fn() as usize;
        let faults: [&dyn Fn(); 6] = [
            &|| unsafe { std::arch::asm!("ldrb wzr, [{0}]", in(reg) area) },
            // The program can read this page and not write it.
            &|| unsafe { std::arch::asm!("strb wzr, [{0}]", in(reg) code) },
            &|| unsafe { std::arch::asm!("ldr {1:w}, [{0}, {1:w}, uxtw #2]", in(reg) area.wrapping_sub(4 << 20), inout(reg) 1u32 << 20 => _) },
            &|| unsafe { std::arch::asm!("ldr {0}, [{0}]", inout(reg) 0u64 => _) },
            &|| unsafe { std::arch::asm!("udf #0") },
            &|| unsafe { std::arch::asm!("brk #1") },
        ];
        for (i, fault) in faults.into_iter().enumerate() {
            NUMBER.store(i as u32 + 1, SeqCst);
            fault();
        }
        for (number, old) in numbers.into_iter().zip(before) {
            unsafe { libc::sigaction(number, &old, std::ptr::null_mut()) };
        }
        assert_eq!(ANSWERS.each_ref().map(|answer| answer.load(SeqCst)), [2, 1, 1, 1, 1, 1, 1]);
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
