/* The processors that share the L3 cache with the current one. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

_Static_assert(sizeof(cpu_set_t) == 128, "near.rs has this size");

/* Reads a small file of the kernel as a text. */
static int read_text(const char *name, char *text, size_t room) {
  int file = open(name, O_RDONLY | O_CLOEXEC);
  if (file < 0) return 0;
  ssize_t size = read(file, text, room - 1);
  close(file);
  text[size > 0 ? size : 0] = 0;
  return size > 0;
}

/* `text` is a list such as 0-7,16-23. */
static void read_list(const char *text, cpu_set_t *set) {
  char *at = (char *)text;
  CPU_ZERO(set);
  while (*at >= '0' && *at <= '9') {
    long first = strtol(at, &at, 10), last = *at == '-' ? strtol(at + 1, &at, 10) : first;
    for (long i = first; i <= last && i < CPU_SETSIZE; i++) CPU_SET(i, set);
    if (*at == ',') at++;
  }
}

/* Of the processors that this thread may use, those with the L3 cache of the current one. Returns how many these are, or 0 if
 * the thread may use no others, or if the kernel does not say it. */
int native_near(cpu_set_t *near) {
  char name[80], text[1024];
  cpu_set_t allowed;
  int cpu = sched_getcpu();
  if (cpu < 0 || sched_getaffinity(0, sizeof allowed, &allowed)) return 0;
  for (int i = 3;; i--) { /* The index is mostly the level. */
    if (i < 0) return 0;
    snprintf(name, sizeof name, "/sys/devices/system/cpu/cpu%d/cache/index%d/level", cpu, i);
    if (read_text(name, text, sizeof text) && text[0] == '3') {
      snprintf(name, sizeof name, "/sys/devices/system/cpu/cpu%d/cache/index%d/shared_cpu_list", cpu, i);
      break;
    }
  }
  if (!read_text(name, text, sizeof text)) return 0;
  read_list(text, near);
  CPU_AND(near, near, &allowed);
  return CPU_EQUAL(near, &allowed) ? 0 : CPU_COUNT(near);
}

/* From now on, this thread and those that it starts run only on these processors. */
void native_stay(const cpu_set_t *set) { sched_setaffinity(0, sizeof *set, set); }
