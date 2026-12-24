//! The memory of the evaluator in the process of Nix, if rustc makes the library. The allocator of Nix is mimalloc, which asks for
//! huge pages: a table of which a thread uses only the first bytes then has 2 MiB. So large areas come from the system, in small
//! pages. With 8 threads, this is a third of the memory of a NixOS system.

use std::alloc::{GlobalAlloc, Layout, System};

unsafe extern "C" {
    fn native_area(bytes: usize) -> *mut u8;
    fn native_area_resize(at: *mut u8, old: usize, new: usize) -> *mut u8;
    fn native_area_end(at: *mut u8, bytes: usize);
}

const PAGE: usize = 4096;
/// An area costs some calls of the system, so small ones must stay in the allocator.
const LARGE: usize = 4 * PAGE;

pub struct Memory;

fn is_large(bytes: usize, align: usize) -> bool {
    bytes >= LARGE && align <= PAGE
}

unsafe impl GlobalAlloc for Memory {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_large(layout.size(), layout.align()) {
            return unsafe { native_area(layout.size()) };
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // An area is zero.
        if is_large(layout.size(), layout.align()) {
            unsafe { self.alloc(layout) }
        } else {
            unsafe { System.alloc_zeroed(layout) }
        }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if is_large(layout.size(), layout.align()) {
            return unsafe { native_area_end(at, layout.size()) };
        }
        unsafe { System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        match (is_large(layout.size(), layout.align()), is_large(bytes, layout.align())) {
            (true, true) => unsafe { native_area_resize(at, layout.size(), bytes) },
            (false, false) => unsafe { System.realloc(at, layout, bytes) },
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
}
