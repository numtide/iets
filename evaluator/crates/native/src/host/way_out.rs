//! A call that ends early, from any depth and also from the handler of a signal.
//!
//! C has `sigsetjmp` for this. Rust cannot call that function, because it returns two times.

use std::arch::naked_asm;
use std::ffi::c_void;

/// Calls `run(argument)`, and writes to `place` what `leave` needs. Returns true, or false if `leave` ended the call.
///
/// # Safety
/// `run` takes this argument. If `leave` ends it, no destructor runs in its frames.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn call(run: extern "C" fn(*mut c_void), argument: *mut c_void, place: *mut *mut c_void) -> bool {
    naked_asm!(
        ".cfi_startproc",
        "push rbp",
        ".cfi_def_cfa_offset 16",
        ".cfi_offset rbp, -16",
        "mov rbp, rsp",
        ".cfi_def_cfa_register rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "sub rsp, 8",
        "mov [rdx], rbp",
        "mov rax, rdi",
        "mov rdi, rsi",
        "call rax",
        "mov eax, 1",
        "lea rsp, [rbp - 40]",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        ".cfi_def_cfa rsp, 8",
        "ret",
        ".cfi_endproc",
    )
}

/// Ends the call that wrote `place`.
///
/// # Safety
/// That call runs on this thread.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn leave(place: *mut c_void) -> ! {
    naked_asm!(
        "lea rsp, [rdi - 40]",
        "xor eax, eax",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// # Safety
/// As above.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn call(run: extern "C" fn(*mut c_void), argument: *mut c_void, place: *mut *mut c_void) -> bool {
    naked_asm!(
        "stp x29, x30, [sp, -160]!",
        "mov x29, sp",
        "stp x19, x20, [sp, 16]",
        "stp x21, x22, [sp, 32]",
        "stp x23, x24, [sp, 48]",
        "stp x25, x26, [sp, 64]",
        "stp x27, x28, [sp, 80]",
        "stp d8, d9, [sp, 96]",
        "stp d10, d11, [sp, 112]",
        "stp d12, d13, [sp, 128]",
        "stp d14, d15, [sp, 144]",
        "str x29, [x2]",
        "mov x9, x0",
        "mov x0, x1",
        "blr x9",
        "mov w0, 1",
        "ldp x29, x30, [sp], 160",
        "ret",
    )
}

/// # Safety
/// As above.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn leave(place: *mut c_void) -> ! {
    naked_asm!(
        "mov sp, x0",
        "ldp x19, x20, [sp, 16]",
        "ldp x21, x22, [sp, 32]",
        "ldp x23, x24, [sp, 48]",
        "ldp x25, x26, [sp, 64]",
        "ldp x27, x28, [sp, 80]",
        "ldp d8, d9, [sp, 96]",
        "ldp d10, d11, [sp, 112]",
        "ldp d12, d13, [sp, 128]",
        "ldp d14, d15, [sp, 144]",
        "mov w0, 0",
        "ldp x29, x30, [sp], 160",
        "ret",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;

    struct Work {
        place: *mut c_void,
        depth: u32,
        leaves: bool,
        done: u32,
    }

    #[inline(never)]
    fn go_down(work: &mut Work, left: u32) -> u64 {
        let room = black_box([left as u64; 20]);
        if left > 0 {
            return go_down(work, left - 1) + room[3];
        }
        if work.leaves {
            // SAFETY: `run` runs in the call that wrote it.
            unsafe { leave(work.place) }
        }
        room[0]
    }

    extern "C" fn run(work: *mut c_void) {
        // SAFETY: the test gives this argument.
        let work = unsafe { &mut *work.cast::<Work>() };
        go_down(work, work.depth);
        work.done += 1;
    }

    #[test]
    fn a_call_ends_or_is_left() {
        let mut work = Work { place: std::ptr::null_mut(), depth: 0, leaves: false, done: 0 };
        let (mut sum, mut real) = (0u64, 1.5f64);
        for depth in 0..100 {
            for leaves in [false, true] {
                work.depth = depth;
                work.leaves = leaves;
                let place = &raw mut work.place;
                // SAFETY: `run` takes a `Work`, and no frame has a destructor.
                let is_good = unsafe { call(run, (&raw mut work).cast(), place) };
                assert_eq!(is_good, !leaves);
                sum += u64::from(depth);
                real *= 1.01;
            }
        }
        assert_eq!((work.done, sum), (100, 9900));
        assert!((real - 1.5 * 1.01f64.powi(200)).abs() < 1e-9);
    }
}
