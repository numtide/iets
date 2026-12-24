/* Address space for the heap, the evaluation stack and tables. */
#define _GNU_SOURCE
#include <errno.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

/* Reserves zeroed bytes at exactly `at`, or anywhere if that is 0. They take memory when touched, and stay out of core
 * dumps. From `huge_from` to HUGE_TO, the pages are huge. Returns the address, or minus an error number. */
/* After some GB, the kernel often has no free area of 2 MiB more. It then looks for one at each fault, and needs up to 12 s
 * for 1 GB. Small pages always need 0.3 s. */
static const size_t HUGE_TO = (size_t)2 << 30, HUGE_PAGE = (size_t)2 << 20;
int64_t native_reserve(uintptr_t at, size_t bytes, size_t huge_from) {
  int flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | (at ? MAP_FIXED_NOREPLACE : 0);
  void *got = mmap((void *)at, bytes, PROT_READ | PROT_WRITE, flags, -1, 0);
  if (got == MAP_FAILED) return -errno;
  if (at && (uintptr_t)got != at) { /* Linux before 4.17 takes the address as a hint. */
    munmap(got, bytes);
    return -EEXIST;
  }
  /* Both are advice: a kernel without them still gives a correct region. */
  madvise(got, bytes, MADV_DONTDUMP);
  size_t huge_to = bytes < HUGE_TO ? bytes : HUGE_TO;
  if (huge_from < huge_to) madvise((char *)got + huge_from, huge_to - huge_from, MADV_HUGEPAGE);
  /* Some systems give huge pages to all that do not refuse them. */
  else madvise(got, bytes, MADV_NOHUGEPAGE);
  return (int64_t)(uintptr_t)got;
}

/* Gives the memory back. The bytes read as zero from now on, or as the file that is mapped there. 0 or an error number. */
int native_discard(uintptr_t at, size_t bytes) { return madvise((void *)at, bytes, MADV_DONTNEED) ? errno : 0; }

/* Takes the memory for all pages of this part in one call. It is advice: without it, each page is a fault later. */
void native_populate(uintptr_t at, size_t bytes) {
  uintptr_t first = at & ~(uintptr_t)4095;
  madvise((void *)first, at + bytes - first, 23); /* MADV_POPULATE_WRITE, which is new in Linux 5.14 */
}

/* Takes these bytes out of the huge pages of `native_reserve`. It is advice, too. */
void native_small_pages(uintptr_t at, size_t bytes) { madvise((void *)at, bytes, MADV_NOHUGEPAGE); }

/* Makes each access to these pages a fault. */
int native_protect(uintptr_t at, size_t bytes) { return mprotect((void *)at, bytes, PROT_NONE) ? errno : 0; }

/* Zeroed pages for an allocator, or NULL. */
void *native_area(size_t bytes) {
  void *got = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
  if (got == MAP_FAILED) return NULL;
  if (bytes >= HUGE_PAGE) madvise(got, bytes, MADV_NOHUGEPAGE);
  return got;
}
void *native_area_resize(void *at, size_t old, size_t bytes) {
#if defined(__has_feature)
#if __has_feature(thread_sanitizer)
  /* It does not see mremap, and then reports the last user of the new addresses. */
  void *copy = native_area(bytes);
  if (copy) memcpy(copy, at, old < bytes ? old : bytes), munmap(at, old);
  return copy;
#endif
#endif
  void *got = mremap(at, old, bytes, MREMAP_MAYMOVE);
  return got == MAP_FAILED ? NULL : got;
}
void native_area_end(void *at, size_t bytes) { munmap(at, bytes); }
