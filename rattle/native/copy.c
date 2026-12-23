/* A copy of this process, which does a part of its work and then ends. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>

/* The copy has only the calling thread, and its messages go to a file in memory. Returns 0 there, and the number of the
 * copy here. `end` is the end of a pipe from the copy. A negative result is minus an error number. */
int64_t native_copy(int *end) {
  int ends[2], messages = memfd_create("messages", MFD_CLOEXEC);
  if (messages < 0) return -errno;
  if (pipe2(ends, O_CLOEXEC)) {
    int error = errno;
    close(messages);
    return -error;
  }
  pid_t here = getpid(), copy = fork();
  int error = errno, is_copy = copy == 0;
  if (is_copy) {
    prctl(PR_SET_PDEATHSIG, SIGKILL);
    if (getppid() != here || dup2(messages, STDERR_FILENO) < 0) _exit(1);
  }
  close(messages);
  close(ends[!is_copy]);
  *end = ends[is_copy];
  if (copy >= 0) return copy;
  close(*end);
  return -error;
}

/* Whether the copy has written a message. */
int native_copy_has_messages(void) { return lseek(STDERR_FILENO, 0, SEEK_END) != 0; }

/* Ends the copy. */
_Noreturn void native_copy_answer(int end, const uint8_t *text, size_t length) {
  while (length > 0) {
    ssize_t written = write(end, text, length);
    if (written < 0 && errno == EINTR) continue;
    if (written < 0) _exit(1);
    text += written;
    length -= written;
  }
  _exit(0);
}

/* Whether the copy ended with an answer. */
int native_copy_is_good(int64_t copy) {
  int status;
  while (waitpid(copy, &status, 0) < 0)
    if (errno != EINTR) return 0;
  return WIFEXITED(status) && WEXITSTATUS(status) == 0;
}
