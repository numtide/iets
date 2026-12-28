//! A second stack for one thread, and the way from one stack to the other.

use std::arch::naked_asm;
use std::ffi::c_void;

use crate::vm;

/// What an endless recursion meets. A frame of Rust touches each page of it.
const GUARD: usize = 1 << 20;

pub(super) struct Stack {
    at: *mut u8,
    bytes: usize,
}

// SAFETY: one thread after the other uses it.
unsafe impl Send for Stack {}

impl Stack {
    /// `None` if the system does not give so much.
    pub fn new(bytes: usize) -> Option<Stack> {
        let at = vm::area(GUARD + bytes);
        // SAFETY: nobody uses the area yet.
        let is_good = !at.is_null() && unsafe { vm::protect(at, GUARD) }.is_ok();
        is_good.then_some(Stack { at, bytes: GUARD + bytes })
    }

    /// The place to which the first `switch` goes. It calls `run(argument)`, which never returns.
    pub fn start(&self, run: extern "C" fn(*mut c_void) -> !, argument: *mut c_void) -> *mut c_void {
        let mut frame = [std::ptr::null_mut::<c_void>(); FRAME];
        frame[RUN] = run as *mut c_void;
        frame[ARGUMENT] = argument;
        frame[RETURN] = enter as *mut c_void;
        // SAFETY: the area is there, and the frame is at its end, which is the end of a page.
        unsafe {
            let place = self.at.add(self.bytes).cast::<[*mut c_void; FRAME]>().sub(1);
            place.write(frame);
            place.cast()
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: the owner is done with it.
        unsafe { vm::end_area(self.at, self.bytes) }
    }
}

/// How ThreadSanitizer knows a stack.
#[cfg(feature = "sanitize")]
pub(super) mod fiber {
    use std::ffi::c_void;

    unsafe extern "C" {
        #[link_name = "__tsan_get_current_fiber"]
        pub fn current() -> *mut c_void;
        #[link_name = "__tsan_create_fiber"]
        pub fn create(flags: u32) -> *mut c_void;
        #[link_name = "__tsan_switch_to_fiber"]
        pub fn switch_to(fiber: *mut c_void, flags: u32);
    }
}

// The registers that a function has to keep, as `switch` writes them. With these numbers of words, the stack has the alignment that
// `enter` needs for its call.
#[cfg(target_arch = "x86_64")]
const FRAME: usize = 9;
#[cfg(target_arch = "x86_64")]
const RUN: usize = 2;
#[cfg(target_arch = "x86_64")]
const ARGUMENT: usize = 3;
#[cfg(target_arch = "x86_64")]
const RETURN: usize = 6;

/// Writes to `from` where this stack goes on, and goes on with the other one at `to`.
///
/// # Safety
/// `to` is from `Stack::start` or from a `switch`, and nobody has used it yet.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub(super) unsafe extern "C" fn switch(from: *mut *mut c_void, to: *mut c_void) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn enter() {
    naked_asm!(".cfi_startproc", ".cfi_undefined rip", "mov rdi, r12", "call r13", "ud2", ".cfi_endproc")
}

#[cfg(target_arch = "aarch64")]
const FRAME: usize = 20;
#[cfg(target_arch = "aarch64")]
const RUN: usize = 0;
#[cfg(target_arch = "aarch64")]
const ARGUMENT: usize = 1;
#[cfg(target_arch = "aarch64")]
const RETURN: usize = 11;

/// # Safety
/// As above.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub(super) unsafe extern "C" fn switch(from: *mut *mut c_void, to: *mut c_void) {
    naked_asm!(
        "sub sp, sp, 160",
        "stp x19, x20, [sp]",
        "stp x21, x22, [sp, 16]",
        "stp x23, x24, [sp, 32]",
        "stp x25, x26, [sp, 48]",
        "stp x27, x28, [sp, 64]",
        "stp x29, x30, [sp, 80]",
        "stp d8, d9, [sp, 96]",
        "stp d10, d11, [sp, 112]",
        "stp d12, d13, [sp, 128]",
        "stp d14, d15, [sp, 144]",
        "mov x9, sp",
        "str x9, [x0]",
        "mov sp, x1",
        "ldp x19, x20, [sp]",
        "ldp x21, x22, [sp, 16]",
        "ldp x23, x24, [sp, 32]",
        "ldp x25, x26, [sp, 48]",
        "ldp x27, x28, [sp, 64]",
        "ldp x29, x30, [sp, 80]",
        "ldp d8, d9, [sp, 96]",
        "ldp d10, d11, [sp, 112]",
        "ldp d12, d13, [sp, 128]",
        "ldp d14, d15, [sp, 144]",
        "add sp, sp, 160",
        "ret",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn enter() {
    naked_asm!(".cfi_startproc", ".cfi_undefined x30", "mov x0, x20", "blr x19", "brk 1", ".cfi_endproc")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null_mut;

    struct Both {
        here: *mut c_void,
        there: *mut c_void,
        number: u64,
        real: f64,
    }

    #[inline(never)]
    fn add_below(both: *mut Both, depth: u32) -> u64 {
        // SAFETY: both stacks use it, one after the other.
        unsafe {
            if depth > 0 {
                return add_below(both, depth - 1) + 1;
            }
            (*both).number += 1;
            (*both).real *= 1.5;
            switch(&raw mut (*both).there, (*both).here);
            (*both).number
        }
    }

    extern "C" fn count(both: *mut c_void) -> ! {
        let both = both.cast::<Both>();
        for depth in 0.. {
            let sum = add_below(both, depth);
            // SAFETY: see above. `format!` needs the right alignment of the stack.
            unsafe {
                assert_eq!(
                    format!("{:?} {sum}", (*both).real),
                    format!("{:?} {}", (*both).real, (*both).number + depth as u64)
                )
            };
        }
        unreachable!()
    }

    #[test]
    fn two_stacks_take_turns() {
        let stack = Stack::new(1 << 20).unwrap();
        let mut both = Both { here: null_mut(), there: null_mut(), number: 0, real: 1.0 };
        let both = &raw mut both;
        // SAFETY: `count` takes this argument, and ends when nobody goes there again.
        unsafe {
            (*both).there = stack.start(count, both.cast());
            for i in 1..=1000 {
                switch(&raw mut (*both).here, (*both).there);
                assert_eq!((*both).number, i);
                (*both).real = 1.0;
            }
        }
    }

    #[test]
    fn a_stack_that_is_too_large() {
        assert!(Stack::new(1 << 60).is_none());
    }
}
