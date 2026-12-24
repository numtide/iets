/* The desk between Nix and the evaluator: one side works while the other one waits. The evaluator has a thread of its own,
 * with a large stack, so its end is only the end of that thread. The interface is eval_core.h. */
#define _GNU_SOURCE
#include "../crates/embed/eval_core.h"
#include <errno.h>
#include <limits.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#if __STDC_VERSION__ >= 202311L
#define NORETURN [[noreturn]]
#else
#define NORETURN _Noreturn
#endif

enum { Q_FILE, Q_FORCE, Q_CALL, Q_FORGET, Q_FLAGS, Q_END };
typedef struct {
  uint32_t what, depth;
  uint64_t id;
  ec_pos pos;
  const ec_ref *argument;
  ec_text path;
  const ec_text *text;
  ec_value *out;
} question;

/* The functions of the evaluator. */
typedef struct {
  uint64_t (*serve)(const question *q, uint32_t is_nested); /* on its main thread */
  int (*quick)(const question *q);                          /* these run on the asking thread, while the main thread waits */
  int (*look)(uint64_t value);
  void (*name)(uint32_t name, ec_text *out);
  void (*error)(uint64_t number, ec_error *out);
  void (*source)(uint32_t file, ec_text *path, size_t *size);
  uint64_t (*count)(uint32_t what);
  void (*names)(const ec_text *names, size_t count);
} functions;

enum { HOST, CORE };
enum { ASK, ANSWER, JOB, DONE };
/* DEAD_NUMBER is the number of the error for all questions after the end. The evaluator counts its own errors from 2. */
enum { DEAD_NUMBER = 1 };

static struct {
  _Alignas(64) _Atomic uint32_t turn;
  _Atomic uint32_t asleep[2];
  uint32_t message;
  question question;
  uint64_t failure;
  void (*run)(void *);
  void *arg;
  _Alignas(64) _Atomic uint32_t dead; /* 0, or the class of all errors from now on */
  _Atomic uint32_t is_broken;         /* threads of the evaluator are left that nobody can end */
  _Atomic uint32_t inside;            /* threads of the evaluator that run a function of the host */
  char why[256];
} desk;

static const ec_host *host;
static atomic_flag is_used = ATOMIC_FLAG_INIT; /* from the start of `native_open` to the end of `close_desk` */
static functions core;
static void (*join)(void); /* waits for the end of the main thread of the evaluator */
static uint64_t asked, crossed, nested;
static uint32_t active; /* questions that wait for their answer */
static _Atomic uint32_t stopped;
enum { MOST_THREADS = 64 };
static _Atomic size_t *_Atomic limits[MOST_THREADS];

void native_catch_for_host(void (*handler)(const char *text, size_t size));
void native_uncatch(void);
int native_own(int is_own);

static int sleep_at(_Atomic uint32_t *word, uint32_t value, const struct timespec *most) {
  return syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, most, NULL, 0) && errno == ETIMEDOUT;
}
static void wake_at(_Atomic uint32_t *word) { syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0); }

static void give(uint32_t to) {
  atomic_store(&desk.turn, to);
  if (atomic_load(&desk.asleep[to])) wake_at(&desk.turn);
}

/* Each thread of the evaluator looks at its limit at each call. It changes the limit itself, and can write over this number.
 * So the asking thread writes it again. The number is below all addresses of a stack, also after some thousands of calls. */
enum { STOPPED_LIMIT = 1 << 24 };
static pthread_mutex_t limits_lock = PTHREAD_MUTEX_INITIALIZER;
static void lower_limits(void) {
  if (!atomic_load(&stopped)) return;
  pthread_mutex_lock(&limits_lock);
  for (int i = 0; i < MOST_THREADS; i++) {
    _Atomic size_t *at = atomic_load(&limits[i]);
    if (at) atomic_store(at, STOPPED_LIMIT);
  }
  pthread_mutex_unlock(&limits_lock);
}

static int64_t nanoseconds(void) {
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return now.tv_sec * (int64_t)1000000000 + now.tv_nsec;
}

/* How long each side waits awake. To wake a thread takes 20 to 90 us, and Nix can ask 300,000 questions with some
 * microseconds between them. After a wait that was longer, the side sleeps early the next time. */
enum { SHORT_WAIT = 20000, LONG_WAIT = 2000000 };
static int64_t awake[2];
static int has_one_processor;

static int is_turn_of(uint32_t me) { return atomic_load_explicit(&desk.turn, memory_order_acquire) == me; }

static int waits_awake(uint32_t me, int64_t end) {
  do {
    for (int i = 0; i < 100; i++) {
      if (is_turn_of(me)) return 1;
      __builtin_ia32_pause();
    }
  } while (nanoseconds() < end);
  return 0;
}

static void take(uint32_t me) {
  if (is_turn_of(me)) return;
  int64_t start = nanoseconds();
  if (!has_one_processor && waits_awake(me, start + awake[me])) return;
  const struct timespec soon = {.tv_nsec = 50000000};
  atomic_store(&desk.asleep[me], 1);
  uint32_t now;
  while ((now = atomic_load(&desk.turn)) != me) {
    if (sleep_at(&desk.turn, now, me == HOST ? &soon : NULL)) lower_limits();
  }
  atomic_store(&desk.asleep[me], 0);
  awake[me] = nanoseconds() - start < LONG_WAIT ? LONG_WAIT : SHORT_WAIT;
}

static void count_processors(void) {
  cpu_set_t set;
  has_one_processor = !sched_getaffinity(0, sizeof set, &set) && CPU_COUNT(&set) == 1;
}

/* ---- The end of an evaluator that cannot go on ---- */

/* Where the asking thread goes on if the evaluator ends on it. */
static __thread sigjmp_buf *way_out;

static void set_why(const char *text, size_t size) {
  while (size && text[size - 1] == '\n') size--;
  if (size >= sizeof desk.why) size = sizeof desk.why - 1;
  memcpy(desk.why, text, size);
  desk.why[size] = 0;
}

NORETURN static void on_end(const char *text, size_t size) {
  static _Atomic uint32_t is_first;
  if (!atomic_fetch_add(&is_first, 1)) {
    set_why(text, size);
    atomic_store(&desk.dead, EC_DEAD);
    atomic_store(&desk.is_broken, 1);
    atomic_store(&stopped, 1);
    lower_limits();
  }
  if (way_out) {
    sigset_t faults;
    sigemptyset(&faults);
    for (int i = 0; i < 5; i++) sigaddset(&faults, (int[]){SIGSEGV, SIGBUS, SIGTRAP, SIGILL, SIGABRT}[i]);
    pthread_sigmask(SIG_UNBLOCK, &faults, NULL);
    siglongjmp(*way_out, 1);
  }
  atomic_store(&desk.turn, HOST);
  wake_at(&desk.turn);
  for (;;) pause();
}

/* Runs code of the evaluator on the asking thread. 0 if the evaluator ended there. */
__attribute__((noinline)) static int on_this_thread(void (*run)(void *), void *arg) {
  sigjmp_buf here, *before = way_out;
  int was_own = native_own(1), is_good = !sigsetjmp(here, 0);
  if (is_good) {
    way_out = &here;
    run(arg);
  }
  way_out = before;
  native_own(was_own);
  return is_good;
}

/* No thread of the evaluator starts a function of the host after its end. */
static void enter(void) {
  atomic_fetch_add(&desk.inside, 1);
  if (atomic_load(&desk.is_broken)) {
    atomic_fetch_sub(&desk.inside, 1);
    for (;;) pause();
  }
}
static void leave(void) { atomic_fetch_sub(&desk.inside, 1); }

/* A copy of the process has only the thread that made it. */
static void on_fork(void) {
  if (!host) return;
  set_why("this process is a copy", 22);
  atomic_store(&desk.dead, EC_DEAD);
  atomic_store(&desk.is_broken, 1);
  atomic_store(&desk.inside, 0);
}

/* ---- For the evaluator ---- */

/* NULL: the memory of the limit goes away. */
void native_watch(uint32_t thread, size_t *limit) {
  pthread_mutex_lock(&limits_lock);
  atomic_store(&limits[thread], (_Atomic size_t *)limit);
  pthread_mutex_unlock(&limits_lock);
}
int native_was_stopped(void) { return atomic_load_explicit(&stopped, memory_order_relaxed); }
void native_functions(const functions *f) { core = *f; }

/* The threads are in order, but somebody else has to do the work. */
void native_refuse(uint32_t class, const char *text, size_t size) {
  set_why(text, size);
  atomic_store(&desk.dead, class);
}

#define ANY_THREAD(call) ({ enter(); uint64_t failure = call; leave(); failure; })
uint64_t native_host_type(ec_text path, uint32_t *out) { return ANY_THREAD(host->type(host->self, path, out)); }
uint64_t native_host_read(ec_text path, void *to, ec_put put) { return ANY_THREAD(host->read(host->self, path, to, put)); }
uint64_t native_host_list(ec_text path, void *to, ec_put_entry put) { return ANY_THREAD(host->list(host->self, path, to, put)); }
uint64_t native_host_locate(ec_text path, void *to, ec_put put) { return ANY_THREAD(host->locate(host->self, path, to, put)); }
uint64_t native_host_references(ec_text path, uint32_t *is_valid, void *to, ec_put put) {
  return ANY_THREAD(host->references(host->self, path, is_valid, to, put));
}
void native_host_add(const ec_object *object, void *to, ec_put put) { enter(); host->add(host->self, object, to, put); leave(); }
void native_host_need(ec_text path) { enter(); host->need(host->self, path); leave(); }

/* Runs a function on the asking thread. It can ask questions, and this thread answers them. */
void native_on_host(void (*run)(void *), void *arg) {
  desk.run = run;
  desk.arg = arg;
  desk.message = JOB;
  give(HOST);
  for (;;) {
    take(CORE);
    if (desk.message == DONE) return;
    question q = desk.question;
    nested++;
    desk.failure = core.serve(&q, 1);
    desk.message = ANSWER;
    give(HOST);
  }
}

/* For the functions that `native_on_host` runs. */
#define OF_HOST(call)                    \
  ({                                     \
    sigjmp_buf *before = way_out;        \
    way_out = NULL;                      \
    int was_own = native_own(0);         \
    __auto_type result = call;           \
    native_own(was_own);                 \
    way_out = before;                    \
    result;                              \
  })
uint64_t native_host_force(uint64_t id, ec_pos pos, uint32_t depth, ec_value *out) {
  return OF_HOST(host->values.force(host->self, id, pos, depth, out));
}
uint64_t native_host_call(uint64_t id, const ec_ref *argument, ec_pos pos, uint32_t depth, ec_value *out) {
  return OF_HOST(host->values.call(host->self, id, argument, pos, depth, out));
}
int native_host_look(uint64_t id) { return OF_HOST(host->values.look(host->self, id)); }
void native_host_name(uint32_t name, ec_text *out) { *out = OF_HOST(host->values.name(host->self, name)); }
void native_host_error(uint64_t number, ec_error *out) {
  memset(out, 0, sizeof *out);
  OF_HOST((host->values.error(host->self, number, out), 0));
}
void native_host_message(const ec_message *message) { OF_HOST((host->message(host->self, message), 0)); }
uint64_t native_host_builtin(ec_text name, ec_pos pos, const ec_ref *arguments, size_t count, uint32_t depth, ec_value *out) {
  return OF_HOST(host->builtin(host->self, name, pos, arguments, count, depth, out));
}
uint64_t native_host_realise(ec_text text, const ec_text *contexts, size_t count, void *to, ec_put put) {
  return OF_HOST(host->realise(host->self, text, contexts, count, to, put));
}
void native_host_place(ec_pos pos, void *to, ec_put put, uint32_t *line, uint32_t *column) {
  OF_HOST((host->place(host->self, pos, to, put, line, column), 0));
}

/* The main thread of the evaluator, from its start to its end. */
void native_serve(uint64_t failure) {
  for (;;) {
    desk.failure = failure;
    desk.message = ANSWER;
    give(HOST);
    take(CORE);
    question q = desk.question;
    if (q.what == Q_END) return;
    failure = core.serve(&q, 0);
  }
}

/* The last act of that thread. `text` says why it cannot start, or it is empty. */
void native_last_answer(const char *text, size_t size) {
  set_why(text, size);
  desk.message = ANSWER;
  desk.failure = size != 0;
  give(HOST);
}

/* ---- For Nix ---- */

/* Waits for the answer, and runs the functions of the host that the evaluator needs for it. */
static uint64_t answered(void) {
  for (;;) {
    take(HOST);
    if (atomic_load(&desk.is_broken)) return DEAD_NUMBER;
    if (desk.message == ANSWER) return desk.failure;
    if (!on_this_thread(desk.run, desk.arg) || atomic_load(&desk.is_broken)) return DEAD_NUMBER;
    desk.message = DONE;
    give(CORE);
  }
}

typedef struct { question *question; int is_known; } quick_call;
static void run_quick(void *p) { quick_call *c = p; c->is_known = core.quick(c->question); }

static uint64_t ask(question q) {
  if (atomic_load(&desk.dead)) return DEAD_NUMBER;
  asked++;
  quick_call quick = {.question = &q};
  if (q.what == Q_FORCE && !on_this_thread(run_quick, &quick)) return DEAD_NUMBER;
  if (quick.is_known) return EC_OK;
  crossed++;
  if (!active) atomic_store(&stopped, 0);
  active++;
  desk.question = q;
  desk.message = ASK;
  give(CORE);
  uint64_t failure = answered();
  active--;
  return atomic_load(&desk.dead) ? DEAD_NUMBER : failure;
}

static uint64_t f_force(void *s, uint64_t v, ec_pos pos, uint32_t depth, ec_value *out) {
  (void)s;
  return ask((question){.what = Q_FORCE, .id = v, .pos = pos, .depth = depth, .out = out});
}
static uint64_t f_call(void *s, uint64_t f, const ec_ref *a, ec_pos pos, uint32_t depth, ec_value *out) {
  (void)s;
  return ask((question){.what = Q_CALL, .id = f, .argument = a, .pos = pos, .depth = depth, .out = out});
}
static uint64_t f_file(void *s, ec_text path, const ec_text *text, uint32_t depth, ec_value *out) {
  (void)s;
  return ask((question){.what = Q_FILE, .path = path, .text = text, .depth = depth, .out = out});
}
static void f_forget(void *s) { (void)s; ask((question){.what = Q_FORGET}); }
static void f_flags(void *s, uint32_t flags) { (void)s; ask((question){.what = Q_FLAGS, .id = flags}); }

typedef struct { uint64_t value; int state; } look_call;
static void run_look(void *p) { look_call *c = p; c->state = core.look(c->value); }
static int f_look(void *s, uint64_t v) {
  (void)s;
  look_call c = {v, EC_WAITING};
  if (!atomic_load(&desk.dead)) on_this_thread(run_look, &c);
  return c.state;
}

typedef struct { uint32_t name; ec_text text; } name_call;
static void run_name(void *p) { name_call *c = p; core.name(c->name, &c->text); }
static ec_text f_name(void *s, uint32_t n) {
  (void)s;
  name_call c = {n, {"", 0}};
  if (!atomic_load(&desk.is_broken)) on_this_thread(run_name, &c);
  return c.text;
}

typedef struct { uint64_t number; ec_error *out; } error_call;
static void run_error(void *p) { error_call *c = p; core.error(c->number, c->out); }
static void f_error(void *s, uint64_t n, ec_error *out) {
  (void)s;
  memset(out, 0, sizeof *out);
  out->status = 1;
  if (n != DEAD_NUMBER && on_this_thread(run_error, &(error_call){n, out})) return;
  out->error_class = atomic_load(&desk.dead);
  out->text = (ec_text){desk.why, strlen(desk.why)};
}

typedef struct { uint32_t file; ec_text *path; size_t *size; } source_call;
static void run_source(void *p) { source_call *c = p; core.source(c->file, c->path, c->size); }
static void f_source(void *s, uint32_t file, ec_text *path, size_t *size) {
  (void)s;
  *path = (ec_text){"", 0};
  *size = 0;
  if (!atomic_load(&desk.is_broken)) on_this_thread(run_source, &(source_call){file, path, size});
}

typedef struct { const ec_text *names; size_t count; } names_call;
static void run_names(void *p) { names_call *c = p; core.names(c->names, c->count); }
static void f_names(void *s, const ec_text *names, size_t count) {
  (void)s;
  if (!atomic_load(&desk.dead)) on_this_thread(run_names, &(names_call){names, count});
}

typedef struct { uint32_t what; uint64_t count; } count_call;
static void run_count(void *p) { count_call *c = p; c->count = core.count(c->what); }
static void f_statistics(void *s, void *to, void (*put)(void *, ec_text, uint64_t)) {
  (void)s;
  static const char *const own_names[] = {"asked", "crossed", "nested"};
  static const char *const names[] = {"bytes", "sources", "values", "threads", "passes"};
  uint64_t counts[] = {asked, crossed, nested};
  for (uint32_t i = 0; i < 3; i++) put(to, (ec_text){own_names[i], strlen(own_names[i])}, counts[i]);
  for (uint32_t i = 0; i < 5 && !atomic_load(&desk.is_broken); i++) {
    count_call c = {i, 0};
    if (on_this_thread(run_count, &c)) put(to, (ec_text){names[i], strlen(names[i])}, c.count);
  }
}

static void f_stop(void *s) {
  (void)s;
  atomic_store(&stopped, 1);
  /* In a handler of a signal, no lock. The memory of the main thread of the evaluator stays until `end`. */
  _Atomic size_t *at = atomic_load(&limits[0]);
  if (at) atomic_store(at, STOPPED_LIMIT);
}

static void close_desk(void) {
  join();
  native_uncatch();
  host = NULL;
  for (int i = 0; i < MOST_THREADS; i++) atomic_store(&limits[i], NULL);
  atomic_flag_clear(&is_used);
}

static void f_end(void *s) {
  (void)s;
  if (atomic_load(&desk.is_broken)) {
    /* The threads that are left never come back to the host. Their memory stays. */
    while (atomic_load(&desk.inside)) usleep(20);
    return;
  }
  desk.question = (question){.what = Q_END};
  desk.message = ASK;
  give(CORE);
  answered();
  if (!atomic_load(&desk.is_broken)) close_desk();
}

static const ec_core own = {
  .version = EC_VERSION, .size = sizeof(ec_core),
  .values = {f_force, f_call, f_look, f_name, f_error},
  .file = f_file, .names = f_names, .source = f_source, .forget_files = f_forget, .set_flags = f_flags, .statistics = f_statistics,
  .stop = f_stop, .end = f_end,
};

static const char *refusal(const ec_host *the_host, const ec_options *options) {
  if (atomic_load(&desk.is_broken)) return "the core of this process has ended with an error";
  if (the_host->version != EC_VERSION || the_host->size != sizeof(ec_host)) return "the host has another version or size";
  if (options->version != EC_VERSION || options->size != sizeof(ec_options)) return "the options have another version or size";
  if (!__builtin_cpu_supports("avx2") || !__builtin_cpu_supports("bmi2") || !__builtin_cpu_supports("fma"))
    return "this processor has no AVX2, BMI2 or FMA";
  return NULL;
}

/* Starts the thread of the evaluator, or writes why not and returns 0. */
typedef int start(const ec_options *options, char *why, size_t room);

const ec_core *native_open(const ec_host *the_host, const ec_options *options, char *why, size_t room, start *run,
                           void (*wait)(void)) {
  static int knows_copies;
  const char *no = refusal(the_host, options);
  if (no) {
    snprintf(why, room, "%s", no);
    return NULL;
  }
  if (atomic_flag_test_and_set(&is_used)) {
    snprintf(why, room, "another evaluation of this process has the core");
    return NULL;
  }
  if (!knows_copies) knows_copies = !pthread_atfork(NULL, NULL, on_fork);
  host = the_host;
  join = wait;
  atomic_store(&desk.dead, 0);
  atomic_store(&desk.turn, CORE);
  asked = crossed = nested = 0;
  active = 0;
  awake[HOST] = awake[CORE] = LONG_WAIT;
  count_processors();
  native_catch_for_host(on_end);
  if (run(options, why, room)) {
    if (!answered()) return &own;
    snprintf(why, room, "%s", desk.why);
  }
  if (!atomic_load(&desk.is_broken)) close_desk();
  return NULL;
}

/* For the test in crates/native/src/host/layout.rs. 0 is the end. */
size_t native_layout(size_t index) {
  static const size_t all[] = {
    sizeof(ec_text), sizeof(ec_ref),
    sizeof(ec_attr), offsetof(ec_attr, value),
    sizeof(ec_formal), offsetof(ec_formal, pos),
    sizeof(ec_function), offsetof(ec_function, formals), offsetof(ec_function, doc_begin),
    sizeof(ec_value), offsetof(ec_value, pos), offsetof(ec_value, count), offsetof(ec_value, attrs),
    sizeof(ec_trace), offsetof(ec_trace, always),
    sizeof(ec_error), offsetof(ec_error, origin), offsetof(ec_error, traces), offsetof(ec_error, distances),
    sizeof(ec_message), offsetof(ec_message, traces),
    sizeof(ec_object), offsetof(ec_object, source), offsetof(ec_object, kept),
    sizeof(ec_builtin), offsetof(ec_builtin, is_external), offsetof(ec_builtin, value),
    sizeof(ec_options), offsetof(ec_options, lint_url_literals), offsetof(ec_options, max_bytes), offsetof(ec_options, builtins),
    sizeof(question), offsetof(question, out),
    sizeof(functions),
  };
  return index < sizeof all / sizeof *all ? all[index] : 0;
}
