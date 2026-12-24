/* Ends the process with a text when a stack or a region is full. Rattle code can't run in a signal handler. */
#define _GNU_SOURCE
#include <signal.h>
#include <stdlib.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <ucontext.h>
#include <unistd.h>

static const char stack_text[] = "error: stack overflow (possible infinite recursion)\n";
static const char file_text[] = "error: a file that the evaluator uses became shorter, or its disk has an error\n";
static const char panic_text[] = "error: panic\n";
static const char trap_text[] = "error: out of stack or table space\n";

/* The guard below a stack: Rattle's has this size, and Linux keeps this gap below the first thread's stack. */
#define STACK_GUARD (1 << 20)

static struct { uintptr_t at; size_t bytes; const char *text; size_t size; } guards[8];
static size_t guard_count;
static int exit_code = 1;

/* In the process of a host, the end of the evaluator is not the end of the process. It does not return. */
static void (*on_end)(const char *text, size_t size);
/* Whether the evaluator made this thread. A fault of another one is for the handler that was there before. */
static __thread int is_own __attribute__((tls_model("initial-exec")));
static struct sigaction before[65];

_Noreturn void native_end(const char *text, size_t size) {
  if (on_end) on_end(text, size);
  if (write(2, text, size) < 0) _exit(exit_code);
  _exit(exit_code);
}
#define end native_end

static int is_foreign(int number, siginfo_t *info, void *context) {
  if (is_own || !on_end) return 0;
  struct sigaction *old = &before[number];
  if (old->sa_flags & SA_SIGINFO) old->sa_sigaction(number, info, context);
  else if (old->sa_handler != SIG_DFL && old->sa_handler != SIG_IGN) old->sa_handler(number);
  else signal(number, SIG_DFL);
  return 1;
}

static void on_fault(int number, siginfo_t *info, void *context) {
  if (is_foreign(number, info, context)) return;
  const greg_t *registers = ((ucontext_t *)context)->uc_mcontext.gregs;
  uintptr_t at = (uintptr_t)info->si_addr, stack = registers[REG_RSP];
  for (size_t i = 0; i < guard_count; i++) {
    if (at - guards[i].at < guards[i].bytes) end(guards[i].text, guards[i].size);
  }
  if (at - (stack - STACK_GUARD) < 2 * STACK_GUARD) end(stack_text, sizeof stack_text - 1);
  if (number == SIGBUS) end(file_text, sizeof file_text - 1);
  if (on_end) {
    static char text[128];
    end(text, snprintf(text, sizeof text, "invalid access at 0x%zx, from 0x%zx\n", (size_t)at, (size_t)registers[REG_RIP]));
  }
  dprintf(2, "error: invalid memory access at 0x%zx, from the code at 0x%zx\n", (size_t)at, (size_t)registers[REG_RIP]);
  signal(number, SIG_DFL); /* The access runs again, and then ends the process. */
}

/* A Rattle function runs `int3` if its frame doesn't fit above the limit in r15, or if the space for tables is full. */
static void on_trap(int number, siginfo_t *info, void *context) {
  const greg_t *registers = ((ucontext_t *)context)->uc_mcontext.gregs;
  if (is_foreign(number, info, context)) return;
  /* A panic of Rattle, and an abort of Rust. */
  if (number != SIGTRAP) end(panic_text, sizeof panic_text - 1);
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

/* Gives this thread a second stack for the handlers. A thread that a handler stops for ever needs one of its own. */
void native_signal_stack(void) {
  const size_t size = 64 << 10;
  is_own = 1;
  sigaltstack(&(stack_t){.ss_sp = malloc(size), .ss_size = size}, NULL);
}

static void catch_with(int number, void (*handler)(int, siginfo_t *, void *)) {
  struct sigaction action = {.sa_sigaction = handler, .sa_flags = SA_SIGINFO | SA_ONSTACK};
  sigaction(number, &action, &before[number]);
}

void native_catch_faults(int code) {
  exit_code = code;
  native_signal_stack();
  catch_with(SIGSEGV, on_fault);
  catch_with(SIGBUS, on_fault);
  catch_with(SIGTRAP, on_trap);
}

/* The same in a process that has another owner. */
void native_catch_for_host(void (*handler)(const char *text, size_t size)) {
  on_end = handler;
  catch_with(SIGSEGV, on_fault);
  catch_with(SIGBUS, on_fault);
  catch_with(SIGTRAP, on_trap);
  catch_with(SIGILL, on_trap);
  catch_with(SIGABRT, on_trap);
}
