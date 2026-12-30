//! The memory of the evaluator in the process of Nix. The allocator of Nix is mimalloc, which asks for
//! huge pages: a table of which a thread uses only the first bytes then has 2 MiB. So large areas come from the system, in small
//! pages. With 8 threads, this is a third of the memory of a NixOS system.

use std::alloc::{GlobalAlloc, Layout, System};

use native::fault::note_memory;
use native::vm::{self, LEAST_PAGE};

/// The system can end the process while such an area gets its pages, so the evaluator ends before.
fn need(bytes: usize) {
    if bytes >= nixeval::sys::LEAST_NEED {
        nixeval::sys::need_memory_for_area(bytes);
    }
}

/// An area costs some calls of the system, so small ones must stay in the allocator.
const LARGE: usize = 4 * LEAST_PAGE;

pub struct Memory;

fn is_large(bytes: usize, align: usize) -> bool {
    bytes >= LARGE && align <= LEAST_PAGE
}

unsafe impl GlobalAlloc for Memory {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_large(layout.size(), layout.align()) {
            need(layout.size());
            return note_memory(vm::area(layout.size()));
        }
        note_memory(unsafe { System.alloc(layout) })
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // An area is zero.
        if is_large(layout.size(), layout.align()) {
            unsafe { self.alloc(layout) }
        } else {
            note_memory(unsafe { System.alloc_zeroed(layout) })
        }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if is_large(layout.size(), layout.align()) {
            return unsafe { vm::end_area(at, layout.size()) };
        }
        unsafe { System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        match (is_large(layout.size(), layout.align()), is_large(bytes, layout.align())) {
            (true, true) => {
                need(bytes.saturating_sub(layout.size()));
                note_memory(unsafe { vm::resize_area(at, layout.size(), bytes) })
            }
            (false, false) => note_memory(unsafe { System.realloc(at, layout, bytes) }),
            _ => {
                // SAFETY: the caller has made sure that the new size is good for this alignment.
                let new = unsafe { self.alloc(Layout::from_size_align_unchecked(bytes, layout.align())) };
                if !new.is_null() {
                    unsafe {
                        std::ptr::copy_nonoverlapping(at, new, layout.size().min(bytes));
                        self.dealloc(at, layout);
                    }
                }
                new
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn grows_and_shrinks_over_the_border() {
        let mut numbers: Vec<u32> = Vec::new();
        for i in 0..100_000 {
            numbers.push(i);
        }
        assert!(numbers.iter().enumerate().all(|(i, &number)| i as u32 == number));
        for count in [20_000, 4097, 100, 1] {
            numbers.truncate(count);
            numbers.shrink_to_fit();
            assert_eq!(numbers.last(), Some(&(count as u32 - 1)));
        }
        assert!(vec![0u8; 1 << 20].iter().all(|&byte| byte == 0));
    }

    /// The system gives an area no other alignment than that of a page, and nobody knows its size when this is compiled.
    #[test]
    fn a_large_alignment() {
        use std::alloc::{Layout, alloc, dealloc};
        for align in [16, 4096, 16 << 10, 64 << 10, 2 << 20] {
            for bytes in [1 << 10, 20 << 10, 3 << 20] {
                let layout = Layout::from_size_align(bytes, align).unwrap();
                // SAFETY: the size is not 0. An area of the system alone can be right by accident, so there are some.
                let all = [(); 5].map(|()| unsafe { alloc(layout) });
                assert!(all.iter().all(|at| !at.is_null() && at.addr() % align == 0), "{layout:?}");
                all.iter().for_each(|&at| unsafe { dealloc(at, layout) });
            }
        }
    }
}
