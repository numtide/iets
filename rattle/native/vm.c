/* Address space for the heap, the evaluation stack and tables. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <sys/mman.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

/* Reserves zeroed bytes at exactly `at`, or anywhere if that is 0. They take memory when touched, and stay out of core
 * dumps. Returns the address, or minus an error number. */
int64_t native_reserve(uintptr_t at, size_t bytes, int huge_pages) {
  int flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | (at ? MAP_FIXED_NOREPLACE : 0);
  void *got = mmap((void *)at, bytes, PROT_READ | PROT_WRITE, flags, -1, 0);
  if (got == MAP_FAILED) return -errno;
  if (at && (uintptr_t)got != at) { /* Linux before 4.17 takes the address as a hint. */
    munmap(got, bytes);
    return -EEXIST;
  }
  /* Both are advice: a kernel without them still gives a correct region. */
  madvise(got, bytes, MADV_DONTDUMP);
  if (huge_pages) madvise(got, bytes, MADV_HUGEPAGE);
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
