//! The program: `nix-instantiate --eval` of Nix 2.36.0.

mod cli;

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::process::ExitCode;

use native::fault::note_memory;
use nixeval::sys::room_for;

/// The evaluator uses native recursion, up to 10,000 levels.
const STACK: usize = 1 << 30;

struct Memory;

#[global_allocator]
static HEAP: Memory = Memory;

unsafe impl GlobalAlloc for Memory {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_memory(unsafe { System.alloc(layout) })
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_memory(unsafe { System.alloc_zeroed(layout) })
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        note_memory(unsafe { System.realloc(at, layout, bytes) })
    }
}

fn main() -> ExitCode {
    native::fault::catch(1);
    let arguments = std::env::args_os().map(OsString::into_vec).collect();
    let status = native::stack::with_stack(room_for(STACK), move || cli::run(arguments));
    std::process::exit(status)
}
