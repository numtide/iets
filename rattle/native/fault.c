/* Ends the process with a text when a stack or a region is full. Rattle code can't run in a signal handler. */
#define _GNU_SOURCE
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <ucontext.h>
#include <unistd.h>

static const char stack_text[] = "error: stack overflow (possible infinite recursion)\n";
static const char file_text[] = "error: a file that the evaluator uses became shorter, or its disk has an error\n";
static const char trap_text[] = "error: out of stack or table space\n";

/* The guard below a stack: Rattle's has this size, and Linux keeps this gap below the first thread's stack. */
#define STACK_GUARD (1 << 20)

static struct { uintptr_t at; size_t bytes; const char *text; size_t size; } guards[8];
static size_t guard_count;
static int exit_code = 1;

static void end(const char *text, size_t size) {
  if (write(2, text, size) < 0) _exit(exit_code);
  _exit(exit_code);
}

static void on_fault(int number, siginfo_t *info, void *context) {
  const greg_t *registers = ((ucontext_t *)context)->uc_mcontext.gregs;
  uintptr_t at = (uintptr_t)info->si_addr, stack = registers[REG_RSP];
  for (size_t i = 0; i < guard_count; i++) {
    if (at - guards[i].at < guards[i].bytes) end(guards[i].text, guards[i].size);
  }
  if (at - (stack - STACK_GUARD) < 2 * STACK_GUARD) end(stack_text, sizeof stack_text - 1);
  if (number == SIGBUS) end(file_text, sizeof file_text - 1);
  dprintf(2, "error: invalid memory access at 0x%zx, from the code at 0x%zx\n", (size_t)at, (size_t)registers[REG_RIP]);
  signal(number, SIG_DFL); /* The access runs again, and then ends the process. */
}

/* A Rattle function runs `int3` if its frame doesn't fit above the limit in r15, or if the space for tables is full. */
static void on_trap(int number, siginfo_t *info, void *context) {
  const greg_t *registers = ((ucontext_t *)context)->uc_mcontext.gregs;
  (void)number, (void)info;
  /* Below zero if the caller's frame ended just at the limit. */
  int64_t room = registers[REG_RSP] - registers[REG_R15];
  if (room < STACK_GUARD) end(stack_text, sizeof stack_text - 1);
  end(trap_text, sizeof trap_text - 1);
}

/* An access to these bytes ends the process with `text`, which has to stay valid. Returns 0 if there is no room. */
int native_guard(uintptr_t at, size_t bytes, const char *text, size_t size) {
  if (guard_count == sizeof guards / sizeof *guards) return 0;
  guards[guard_count].at = at, guards[guard_count].bytes = bytes;
  guards[guard_count].text = text, guards[guard_count].size = size;
  guard_count++;
  return 1;
}

/* Gives this thread a second stack for the handlers. All threads share it, since the handlers end the process. */
void native_signal_stack(void) {
  static char other_stack[64 << 10];
  sigaltstack(&(stack_t){.ss_sp = other_stack, .ss_size = sizeof other_stack}, NULL);
}

void native_catch_faults(int code) {
  struct sigaction action = {.sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_ONSTACK};
  exit_code = code;
  native_signal_stack();
  sigaction(SIGSEGV, &action, NULL);
  sigaction(SIGBUS, &action, NULL);
  action.sa_sigaction = on_trap;
  sigaction(SIGTRAP, &action, NULL);
}
