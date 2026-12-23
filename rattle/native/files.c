/* Whole files by the fewest system calls. Each `path` needs no zero at its end. It starts at the open folder `dir`, or at
 * the working directory if that is negative. A negative result is minus an error number. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

static int open_file(int dir, const char *path, size_t length, struct stat *about) {
  char name[PATH_MAX];
  if (length >= sizeof name) return -ENAMETOOLONG;
  if (memchr(path, 0, length)) return -EINVAL;
  memcpy(name, path, length);
  name[length] = 0;
  int file = openat(dir < 0 ? AT_FDCWD : dir, name, O_RDONLY | O_CLOEXEC);
  if (file < 0) return -errno;
  if (!fstat(file, about)) return file;
  int error = errno;
  close(file);
  return -error;
}

/* A regular file has `expected` bytes. For others that is SIZE_MAX, and only a read of 0 bytes ends them. */
static int64_t read_all(int file, uint8_t *to, size_t room, size_t expected) {
  size_t have = 0;
  while (have < expected && have < room) {
    ssize_t got = read(file, to + have, room - have);
    if (got < 0 && errno == EINTR) continue;
    if (got < 0) return -errno;
    if (got == 0) return have;
    have += got;
  }
  return have < expected ? room + 1 : have;
}

/* Nix takes the size from the status, so a file in /proc is empty. Returns the size. If that is over `room`, the caller asks again with more room, or maps the file. `changed` gets the time of the last change in seconds. */
int64_t native_read_file(int dir, const char *path, size_t length, uint8_t *to, size_t room, int64_t *changed) {
  struct stat about;
  int file = open_file(dir, path, length, &about);
  if (file < 0) return file;
  *changed = about.st_mtime;
  size_t size = S_ISREG(about.st_mode) ? (size_t)about.st_size : SIZE_MAX;
  int64_t result = size != SIZE_MAX && size > room ? (int64_t)size : read_all(file, to, room, size);
  close(file);
  return result;
}

/* Maps a regular file that isn't empty, with at least `after` readable zeros after its end, and returns its address. */
int64_t native_map_file(int dir, const char *path, size_t length, size_t after, size_t *size) {
  struct stat about;
  int file = open_file(dir, path, length, &about), flags = MAP_PRIVATE | MAP_POPULATE;
  if (file < 0) return file;
  *size = about.st_size;
  void *at = NULL;
  if (-*size % 4096 < after) { /* The last page has too few zeros, so another one follows it. */
    at = mmap(NULL, *size + after, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    flags |= MAP_FIXED;
  }
  if (at != MAP_FAILED) at = mmap(at, *size, PROT_READ, flags, file, 0);
  int64_t result = at == MAP_FAILED ? -errno : (int64_t)(uintptr_t)at;
  close(file);
  return result;
}
