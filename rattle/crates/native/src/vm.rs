//! Regions of address space, at an address that the program chooses.

use std::io::{Error, Result};
use std::ptr::without_provenance_mut;

unsafe extern "C" {
    fn native_reserve(at: usize, bytes: usize, huge_from: usize) -> i64;
    fn native_discard(at: usize, bytes: usize) -> i32;
    fn native_protect(at: usize, bytes: usize) -> i32;
    fn native_populate(at: usize, bytes: usize);
    fn native_small_pages(at: usize, bytes: usize);
    fn native_area_end(at: usize, bytes: usize);
}

/// `reserve` without huge pages.
pub const SMALL_PAGES: usize = usize::MAX;

/// Reserves zeroed bytes at exactly `at`, which has to start a page, or anywhere if it is 0. Only touched pages take memory.
/// From the byte `huge_from` on, a page is 2 MiB.
pub fn reserve(at: usize, bytes: usize, huge_from: usize) -> Result<*mut u8> {
    let got = unsafe { native_reserve(at, bytes, huge_from) };
    if got < 0 { Err(Error::from_raw_os_error(-got as i32)) } else { Ok(without_provenance_mut(got as usize)) }
}

/// Gives the memory of these pages back. From now on they read as zero, or as the file that is mapped there.
///
/// # Safety
/// They are the caller's region, and nobody needs what was written there.
pub unsafe fn discard(at: *const u8, bytes: usize) -> Result<()> {
    check(unsafe { native_discard(at.addr(), bytes) })
}

/// Takes the memory for the pages of this part in one call, which is cheaper than a fault for each page. It changes no
/// byte.
pub fn populate(at: *const u8, bytes: usize) {
    unsafe { native_populate(at.addr(), bytes) }
}

/// Takes a part of a region with huge pages out of them.
pub fn use_small_pages(at: *const u8, bytes: usize) {
    unsafe { native_small_pages(at.addr(), bytes) }
}

/// Makes each access to these pages a fault. `fault::guard` gives that fault a text.
///
/// # Safety
/// As for `discard`.
pub unsafe fn protect(at: *const u8, bytes: usize) -> Result<()> {
    check(unsafe { native_protect(at.addr(), bytes) })
}

/// Gives the addresses back, too.
///
/// # Safety
/// As for `discard`, and nobody uses them any more.
pub unsafe fn release(at: *const u8, bytes: usize) {
    unsafe { native_area_end(at.addr(), bytes) }
}

fn check(error: i32) -> Result<()> {
    if error == 0 { Ok(()) } else { Err(Error::from_raw_os_error(error)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: usize = 0x6000_0000;
    const BYTES: usize = 24 << 30;

    #[test]
    fn reserves_once_and_gives_back() {
        let heap = reserve(AT, BYTES, 0).unwrap();
        assert_eq!(heap.addr(), AT);
        assert_eq!(reserve(AT + (1 << 30), 4096, SMALL_PAGES).unwrap_err().raw_os_error(), Some(17));
        assert!(reserve(0, 1 << 30, SMALL_PAGES).unwrap().addr() > AT + BYTES);

        let page = without_provenance_mut::<u8>(AT + BYTES - 4096);
        unsafe {
            assert_eq!(page.read(), 0);
            page.write(7);
            assert_eq!(page.read(), 7);
            discard(page, 4096).unwrap();
            assert_eq!(page.read(), 0);
        }
    }

    /// `nh` in `/proc/self/smaps`, also on a system that gives huge pages to everybody.
    #[test]
    fn small_pages_refuse_huge_ones() {
        const AREA: usize = 1 << 28;
        let start = reserve(0, AREA, SMALL_PAGES).unwrap().addr();
        let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let has_start = |line: &&str| {
            let (from, to) = line.split(' ').next().and_then(|range| range.split_once('-')).unwrap_or_default();
            let of = |number| usize::from_str_radix(number, 16).unwrap_or(0);
            (of(from)..of(to)).contains(&start)
        };
        let flags = maps.lines().skip_while(|line| !has_start(line)).find(|line| line.starts_with("VmFlags:")).unwrap();
        // A kernel without huge pages does not have the flag.
        assert!(flags.contains(" nh") || !std::path::Path::new("/sys/kernel/mm/transparent_hugepage").exists());
    }
}
