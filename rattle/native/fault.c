/* Ends the process with a text when a stack or a region is full. Rattle code can't run in a signal handler. */
#define _GNU_SOURCE
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <ucontext.h>
#include <unistd.h>

static const char stack_text[] = "error: stack overflow (possible infinite recursion)\n";
static const char file_text[] = "error: a file that the evaluator uses became shorter, or its disk has an error\n";
static const char panic_text[] = "error: panic\n";
static const char trap_text[] = "error: out of stack or table space\n";

#ifdef __aarch64__
#define SP(context) ((context)->uc_mcontext.sp)
#define PC(context) ((context)->uc_mcontext.pc)
#else
#define SP(context) ((uintptr_t)(context)->uc_mcontext.gregs[REG_RSP])
#define PC(context) ((uintptr_t)(context)->uc_mcontext.gregs[REG_RIP])
#endif

/* The guard below a stack: Rattle's has this size, and Linux keeps this gap below the first thread's stack. */
#define STACK_GUARD (1 << 20)

static struct { uintptr_t at; size_t bytes; const char *text; size_t size; } guards[8];
static size_t guard_count;
static int exit_code = 1;

/* In the process of a host, the end of the evaluator is not the end of the process. It does not return. */
static void (*on_end)(const char *text, size_t size);
/* Whether this thread runs code of the evaluator. Another fault is for the handler that was there before. */
static __thread int is_own;
static struct sigaction before[65];
/* The threads of the next evaluator use the same ones again. */
enum { MOST_STACKS = 64, SIGNAL_STACK = 64 << 10 };
static void *stacks[MOST_STACKS];
static _Atomic size_t stack_count;
static const int faults[] = {SIGSEGV, SIGBUS, SIGTRAP, SIGILL, SIGABRT};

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
  uintptr_t at = (uintptr_t)info->si_addr, stack = SP((ucontext_t *)context), code = PC((ucontext_t *)context);
  for (size_t i = 0; i < guard_count; i++) {
    if (at - guards[i].at < guards[i].bytes) end(guards[i].text, guards[i].size);
  }
  if (at - (stack - STACK_GUARD) < 2 * STACK_GUARD) end(stack_text, sizeof stack_text - 1);
  if (number == SIGBUS) end(file_text, sizeof file_text - 1);
  if (on_end) {
    static char text[128];
    end(text, snprintf(text, sizeof text, "invalid access at 0x%zx, from 0x%zx\n", (size_t)at, (size_t)code));
  }
  dprintf(2, "error: invalid memory access at 0x%zx, from the code at 0x%zx\n", (size_t)at, (size_t)code);
  signal(number, SIG_DFL); /* The access runs again, and then ends the process. */
}

/* A Rattle function runs `int3` if its frame doesn't fit above the limit in r15, or if the space for tables is full. */
static void on_trap(int number, siginfo_t *info, void *context) {
  if (is_foreign(number, info, context)) return;
#ifdef __x86_64__
  /* A panic of Rattle, and an abort of Rust. */
  if (number != SIGTRAP) end(panic_text, sizeof panic_text - 1);
  const greg_t *registers = ((ucontext_t *)context)->uc_mcontext.gregs;
  /* Below zero if the caller's frame ended just at the limit. */
  int64_t room = registers[REG_RSP] - registers[REG_R15];
  if (room < STACK_GUARD) end(stack_text, sizeof stack_text - 1);
  end(trap_text, sizeof trap_text - 1);
#else
  end(panic_text, sizeof panic_text - 1);
#endif
}

/* An access to these bytes ends the process with `text`, which has to stay valid. Returns 0 if there is no room. */
int native_guard(uintptr_t at, size_t bytes, const char *text, size_t size) {
  if (guard_count == sizeof guards / sizeof *guards) return 0;
  guards[guard_count].at = at, guards[guard_count].bytes = bytes;
  guards[guard_count].text = text, guards[guard_count].size = size;
  guard_count++;
  return 1;
}

/* Not from `malloc`: its first memory can lie where the heap of the evaluator has to be. */
static void *new_stack(void) {
  size_t number = atomic_fetch_add(&stack_count, 1);
  if (number < MOST_STACKS && stacks[number]) return stacks[number];
  void *stack = mmap(NULL, SIGNAL_STACK, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (stack == MAP_FAILED) end(trap_text, sizeof trap_text - 1);
  if (number < MOST_STACKS) stacks[number] = stack;
  return stack;
}

/* Gives this thread a second stack for the handlers. A thread that a handler stops for ever needs one of its own. */
void native_signal_stack(void) {
  is_own = 1;
  sigaltstack(&(stack_t){.ss_sp = new_stack(), .ss_size = SIGNAL_STACK}, NULL);
  if (!on_end) return;
  /* The other signals are for the threads of the host. */
  sigset_t others;
  sigfillset(&others);
  for (size_t i = 0; i < sizeof faults / sizeof *faults; i++) sigdelset(&others, faults[i]);
  pthread_sigmask(SIG_BLOCK, &others, NULL);
}

/* Says whether this thread runs code of the evaluator from now on. Returns what it was before. */
int native_own(int now) {
  int was = is_own;
  is_own = now;
  return was;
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
  for (size_t i = 0; i < sizeof faults / sizeof *faults; i++) catch_with(faults[i], i < 2 ? on_fault : on_trap);
}

/* Gives the signals back to the host. */
void native_uncatch(void) {
  for (size_t i = 0; i < sizeof faults / sizeof *faults; i++) sigaction(faults[i], &before[faults[i]], NULL);
  on_end = NULL;
  atomic_store(&stack_count, 0);
}
