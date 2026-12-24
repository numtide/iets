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

/* Nix refuses each file that isn't regular with one text, so all of them get the error of a folder. */
static int open_file(int dir, const char *path, size_t length, int flags, struct stat *about) {
  char name[PATH_MAX];
  if (length >= sizeof name) return -ENAMETOOLONG;
  if (memchr(path, 0, length)) return -EINVAL;
  memcpy(name, path, length);
  name[length] = 0;
  /* An open of a pipe waits for a writer without O_NONBLOCK. */
  int file = openat(dir < 0 ? AT_FDCWD : dir, name, O_RDONLY | O_CLOEXEC | O_NONBLOCK | flags);
  if (file < 0) return -errno;
  int error = fstat(file, about) ? errno : S_ISREG(about->st_mode) ? 0 : EISDIR;
  if (!error) return file;
  close(file);
  return -error;
}

/* The error is ENODATA if the file has fewer bytes than its status says. */
static int64_t read_all(int file, uint8_t *to, size_t size) {
  size_t have = 0;
  while (have < size) {
    ssize_t got = read(file, to + have, size - have);
    if (got < 0 && errno == EINTR) continue;
    if (got <= 0) return got ? -errno : -ENODATA;
    have += got;
  }
  return have;
}

/* `changed` is the time of the last change in seconds. */
struct facts {
  int64_t changed;
  uint32_t mode;
};

/* Nix takes the size from the status, so a file in /proc is empty. Returns the size. If that is over `room`, the caller asks again with more room, or maps the file. A link is an error if `follow` is 0. */
int64_t native_read_file(int dir, const char *path, size_t length, uint8_t *to, size_t room, int follow,
                         struct facts *facts) {
  struct stat about;
  int file = open_file(dir, path, length, follow ? 0 : O_NOFOLLOW, &about);
  if (file < 0) return file;
  *facts = (struct facts){about.st_mtime, about.st_mode};
  size_t size = about.st_size;
  int64_t result = size > room ? (int64_t)size : read_all(file, to, size);
  close(file);
  return result;
}

/* Maps a file that isn't empty, with at least `after` readable zeros after its end, and returns its address. */
int64_t native_map_file(int dir, const char *path, size_t length, size_t after, size_t *size) {
  struct stat about;
  int file = open_file(dir, path, length, 0, &about), flags = MAP_PRIVATE | MAP_POPULATE;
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
