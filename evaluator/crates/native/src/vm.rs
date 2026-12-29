//! Regions of address space, at an address that the program chooses.

use std::io::{Error, Result};
use std::ptr::{null_mut, without_provenance_mut};

#[cfg(target_os = "macos")]
use crate::macos::{
    ANYWHERE, MADV_DONTDUMP, MADV_HUGEPAGE, MADV_NOHUGEPAGE, MADV_POPULATE_WRITE, MAP_FIXED_NOREPLACE, used_memory,
};
#[cfg(not(target_os = "macos"))]
use libc::{MADV_DONTDUMP, MADV_HUGEPAGE, MADV_NOHUGEPAGE, MADV_POPULATE_WRITE, MAP_FIXED_NOREPLACE};
use libc::{MAP_ANONYMOUS, MAP_FAILED, MAP_NORESERVE, MAP_PRIVATE, PROT_NONE, PROT_READ, PROT_WRITE};

/// A multiple of the size of a page. On ARM, the kernel decides between 4, 16 and 64 KiB.
pub const PAGE: usize = if cfg!(target_arch = "aarch64") { 64 << 10 } else { LEAST_PAGE };

#[cfg(not(target_os = "macos"))]
const ANYWHERE: usize = 0;

/// The smallest page that a system can have. Nothing more is sure about the start of an area, or about the zeros after the end of a
/// file.
pub const LEAST_PAGE: usize = 4096;

/// The size of a page of this kernel.
pub fn page() -> usize {
    // SAFETY: it only gives a number.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// `reserve` without huge pages.
pub const SMALL_PAGES: usize = usize::MAX;

/// After some GB, the kernel often has no free area of 2 MiB more. It then looks for one at each fault, and needs up to 12 s
/// for 1 GB. Small pages always need 0.3 s.
const HUGE_TO: usize = 2 << 30;
const HUGE_PAGE: usize = 2 << 20;

/// The smaller one of `ulimit -v` and `ulimit -d` in bytes: for Linux, a private area that a program can write is data.
pub fn limit() -> Option<usize> {
    let of = |what| {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: the call only writes to `limit`.
        let is_known = unsafe { libc::getrlimit(what, &mut limit) } == 0;
        (is_known && limit.rlim_cur != libc::RLIM_INFINITY).then_some(limit.rlim_cur as usize)
    };
    [of(libc::RLIMIT_AS), of(libc::RLIMIT_DATA)].into_iter().flatten().min()
}

/// Reserves zeroed bytes at exactly `at`, which has to start a page, or anywhere if it is 0. Only touched pages take memory,
/// and a core dump does not have them. From the byte `huge_from` to `HUGE_TO`, a page is 2 MiB. A kernel with larger pages has huge
/// pages of 32 or 512 MiB, and then all are small.
pub fn reserve(at: usize, bytes: usize, huge_from: usize) -> Result<*mut u8> {
    let wanted = without_provenance_mut::<u8>(if at == 0 { ANYWHERE } else { at });
    let got = map_zeros(wanted, bytes, if at == 0 { 0 } else { MAP_FIXED_NOREPLACE })?;
    if at != 0 && got != wanted {
        // macOS and Linux before 4.17 take the address as a hint.
        // SAFETY: nobody knows this area yet.
        unsafe { end_area(got, bytes) };
        return Err(Error::from_raw_os_error(libc::EEXIST));
    }
    advise(got, bytes, MADV_DONTDUMP);
    let huge_to = bytes.min(HUGE_TO);
    if huge_from < huge_to && page() == LEAST_PAGE {
        advise(got.wrapping_add(huge_from), huge_to - huge_from, MADV_HUGEPAGE);
    } else {
        // Some systems give huge pages to all that do not refuse them.
        use_small_pages(got, bytes);
    }
    Ok(got)
}

fn map_zeros(at: *mut u8, bytes: usize, more_flags: i32) -> Result<*mut u8> {
    let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | more_flags;
    // SAFETY: without MAP_FIXED, no other area changes.
    let got = unsafe { libc::mmap(at.cast(), bytes, PROT_READ | PROT_WRITE, flags, -1, 0) };
    if got == MAP_FAILED { Err(Error::last_os_error()) } else { Ok(got.cast()) }
}

/// For advice that changes no byte. A kernel that does not know it still gives a correct program.
fn advise(at: *const u8, bytes: usize, advice: i32) {
    if cfg!(not(target_os = "macos")) {
        // SAFETY: see above.
        unsafe { libc::madvise(at.cast_mut().cast(), bytes, advice) };
    }
}

/// Gives the memory of these pages back. From now on they read as zero.
///
/// # Safety
/// They are the caller's region, and nobody needs what was written there.
pub unsafe fn discard(at: *const u8, bytes: usize) -> Result<()> {
    #[cfg(target_os = "macos")]
    return unsafe { crate::macos::discard(at, bytes) };
    #[cfg(not(target_os = "macos"))]
    unsafe {
        let_go(at, bytes)
    }
}

/// Gives the memory of a part of a mapped file back. The next access reads the file again.
///
/// # Safety
/// As for `discard`, but nobody has written there.
pub unsafe fn let_go(at: *const u8, bytes: usize) -> Result<()> {
    checked(unsafe { libc::madvise(at.cast_mut().cast(), bytes, libc::MADV_DONTNEED) })
}

/// Takes the memory for the pages of this part in one call, which is cheaper than a fault for each page. It changes no
/// byte.
pub fn populate(at: *const u8, bytes: usize) {
    let before = at.addr() % PAGE;
    advise(at.wrapping_sub(before), bytes + before, MADV_POPULATE_WRITE);
}

/// Takes a part of a region with huge pages out of them.
pub fn use_small_pages(at: *const u8, bytes: usize) {
    advise(at, bytes, MADV_NOHUGEPAGE);
}

/// Makes each access to these pages a fault. `fault::guard` gives that fault a text.
///
/// # Safety
/// As for `discard`.
pub unsafe fn protect(at: *const u8, bytes: usize) -> Result<()> {
    checked(unsafe { libc::mprotect(at.cast_mut().cast(), bytes, PROT_NONE) })
}

/// Gives the addresses back, too.
///
/// # Safety
/// As for `discard`, and nobody uses them any more.
pub unsafe fn release(at: *const u8, bytes: usize) {
    unsafe { end_area(at.cast_mut(), bytes) }
}

/// The bytes of this process in the memory, and those that are not of files.
#[cfg(not(target_os = "macos"))]
fn used_memory() -> Option<[usize; 2]> {
    let text = std::fs::read_to_string("/proc/self/statm").ok()?;
    let mut numbers = text.split(' ').skip(1).map_while(|number| number.parse::<usize>().ok());
    let (all, of_files) = (numbers.next()?, numbers.next()?);
    Some([all * page(), all.saturating_sub(of_files) * page()])
}

/// The memory of this process, if the system tells it.
pub fn resident() -> Option<usize> {
    used_memory().map(|[all, _]| all)
}

/// Without the pages of files.
pub fn private_bytes() -> Option<usize> {
    used_memory().map(|[_, private]| private)
}

fn checked(status: i32) -> Result<()> {
    if status == 0 { Ok(()) } else { Err(Error::last_os_error()) }
}

/// Zeroed pages for an allocator, or null.
pub fn area(bytes: usize) -> *mut u8 {
    let Ok(got) = map_zeros(null_mut(), bytes, 0) else { return null_mut() };
    if bytes >= HUGE_PAGE {
        use_small_pages(got, bytes);
    }
    got
}

/// The area can have another address then. If the result is null, the old one stays.
///
/// # Safety
/// `at` is from `area` or from this function, and has `old` bytes.
pub unsafe fn resize_area(at: *mut u8, old: usize, bytes: usize) -> *mut u8 {
    #[cfg(not(target_os = "macos"))]
    if !cfg!(feature = "sanitize") {
        let got = unsafe { libc::mremap(at.cast(), old, bytes, libc::MREMAP_MAYMOVE) };
        return if got == MAP_FAILED { null_mut() } else { got.cast() };
    }
    // ThreadSanitizer does not see `mremap`, and then reports the last user of the new addresses. macOS does not have it.
    let copy = area(bytes);
    if !copy.is_null() {
        unsafe {
            std::ptr::copy_nonoverlapping(at, copy, old.min(bytes));
            end_area(at, old);
        }
    }
    copy
}

/// # Safety
/// As for `resize_area`, and nobody uses the area after this.
pub unsafe fn end_area(at: *mut u8, bytes: usize) {
    unsafe { libc::munmap(at.cast(), bytes) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: usize = if cfg!(target_os = "macos") { 1 << 43 } else { 0x6000_0000 };
    const BYTES: usize = 24 << 30;

    #[test]
    fn reserves_once_and_gives_back() {
        let heap = reserve(AT, BYTES, 0).unwrap();
        assert_eq!(heap.addr(), AT);
        assert_eq!(reserve(AT + (1 << 30), PAGE, SMALL_PAGES).unwrap_err().raw_os_error(), Some(17));
        assert!(reserve(0, 1 << 30, SMALL_PAGES).unwrap().addr() > AT + BYTES);

        let page = without_provenance_mut::<u8>(AT + BYTES - PAGE);
        unsafe {
            assert_eq!(page.read(), 0);
            page.write(7);
            assert_eq!(page.read(), 7);
            discard(page, PAGE).unwrap();
            assert_eq!(page.read(), 0);
        }
    }

    #[test]
    fn an_area_keeps_its_bytes() {
        let sizes = [LEAST_PAGE, 40 * LEAST_PAGE, 3 * LEAST_PAGE, 2 * HUGE_PAGE];
        let mut at = area(sizes[0]);
        unsafe { at.write_bytes(7, sizes[0]) };
        for size in sizes.windows(2) {
            at = unsafe { resize_area(at, size[0], size[1]) };
            assert!(!at.is_null());
            assert_eq!(unsafe { (at.read(), at.add(sizes[0] - 1).read(), at.add(size[1] - 1).read()) }, (7, 7, 0));
        }
        unsafe { end_area(at, 2 * HUGE_PAGE) };
    }

    /// `nh` in `/proc/self/smaps`, also on a system that gives huge pages to everybody.
    #[cfg(target_os = "linux")]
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
