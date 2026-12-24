/* The desk between Nix and the evaluator: one side works while the other one waits. The evaluator has a thread of its own,
 * with a large stack, so its end is only the end of that thread. The interface is eval_core.h. */
#define _GNU_SOURCE
#include "../crates/embed/eval_core.h"
#include <errno.h>
#include <limits.h>
#include <linux/futex.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

enum { Q_FILE, Q_FORCE, Q_CALL, Q_FORGET, Q_END, Q_FAULT };
typedef struct {
  uint32_t what, depth;
  uint64_t id;
  const ec_ref *argument;
  ec_text path;
  const ec_text *text;
  ec_value *out;
} question;

/* The functions of the evaluator. */
typedef struct {
  uint64_t (*serve)(const question *q);              /* on its main thread */
  int (*quick)(const question *q, uint64_t *failure); /* on the asking thread, while the main thread waits */
  int (*look)(uint64_t value);
  ec_text (*name)(uint32_t name);
  void (*error)(uint64_t number, ec_error *out);
  void (*source)(uint32_t file, ec_text *path, size_t *size);
  uint64_t (*count)(uint32_t what);
} functions;

enum { HOST, CORE };
enum { ASK, ANSWER, JOB, DONE };

static struct {
  _Alignas(64) _Atomic uint32_t turn;
  _Atomic uint32_t asleep[2];
  uint32_t message;
  question question;
  uint64_t failure;
  void (*run)(void *);
  void *arg;
  _Alignas(64) _Atomic uint32_t dead; /* 0, or a class */
  _Atomic uint32_t inside;
  char why[256];
} desk;

static const ec_host *host;
static functions core;
static uint64_t asked, crossed, nested;
static _Atomic uint32_t stopped;
static _Atomic size_t *_Atomic limit;

int nixeval_serve(const ec_options *options);
void native_catch_for_host(void (*handler)(const char *text, size_t size));

static void sleep_at(_Atomic uint32_t *word, uint32_t value) { syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, NULL, NULL, 0); }
static void wake_at(_Atomic uint32_t *word) { syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0); }
static void give(uint32_t to) {
  atomic_store(&desk.turn, to);
  if (atomic_load(&desk.asleep[to])) wake_at(&desk.turn);
}
static void take(uint32_t me) {
  for (int i = 0; i < 1000; i++) {
    if (atomic_load_explicit(&desk.turn, memory_order_acquire) == me) return;
    __builtin_ia32_pause();
  }
  atomic_store(&desk.asleep[me], 1);
  uint32_t now;
  while ((now = atomic_load(&desk.turn)) != me) sleep_at(&desk.turn, now);
  atomic_store(&desk.asleep[me], 0);
}

static _Noreturn void die(uint32_t class, const char *text, size_t size) {
  uint32_t alive = 0;
  if (atomic_compare_exchange_strong(&desk.dead, &alive, class)) {
    while (size && text[size - 1] == '\n') size--;
    if (size >= sizeof desk.why) size = sizeof desk.why - 1;
    memcpy(desk.why, text, size);
    atomic_store(&desk.turn, HOST);
    wake_at(&desk.turn);
  }
  for (;;) pause();
}
static void on_end(const char *text, size_t size) { die(EC_DEAD, text, size); }
void native_end_careful(const char *text, size_t size) { die(EC_CAREFUL, text, size); }

static void enter(void) {
  atomic_fetch_add(&desk.inside, 1);
  if (atomic_load(&desk.dead)) {
    atomic_fetch_sub(&desk.inside, 1);
    for (;;) pause();
  }
}
static void leave(void) { atomic_fetch_sub(&desk.inside, 1); }

/* ---- For the evaluator ---- */

void native_watch(size_t *the_limit) { limit = (_Atomic size_t *)the_limit; }
int native_was_stopped(void) { return atomic_load(&stopped); }
const char *native_env(const char *name) { return getenv(name); }
void native_functions(const functions *f) { core = *f; }

uint64_t native_host_kind(ec_text path, uint32_t *out) { enter(); uint64_t f = host->type(host->self, path, out); leave(); return f; }
uint64_t native_host_read(ec_text path, void *to, ec_put put) { enter(); uint64_t f = host->read(host->self, path, to, put); leave(); return f; }
uint64_t native_host_list(ec_text path, void *to, ec_put_entry put) { enter(); uint64_t f = host->list(host->self, path, to, put); leave(); return f; }
uint64_t native_host_locate(ec_text path, void *to, ec_put put) { enter(); uint64_t f = host->locate(host->self, path, to, put); leave(); return f; }
uint64_t native_host_references(ec_text path, uint32_t *valid, void *to, ec_put put) { enter(); uint64_t f = host->references(host->self, path, valid, to, put); leave(); return f; }
void native_host_add(const ec_object *object) { enter(); host->add(host->self, object); leave(); }
void native_host_message(const ec_message *message) { enter(); host->message(host->self, message); leave(); }
void native_host_error(uint64_t number, ec_error *out) { memset(out, 0, sizeof *out); host->values.error(host->self, number, out); }
void native_host_place(ec_pos pos, void *to, ec_put put, uint32_t *line, uint32_t *column) { host->place(host->self, pos, to, put, line, column); }
ec_text native_host_name(uint32_t name) { return host->values.name(host->self, name); }

/* Runs a function on the asking thread. It can ask questions, and this thread answers them. */
static void on_host(void (*run)(void *), void *arg) {
  desk.run = run;
  desk.arg = arg;
  desk.message = JOB;
  give(HOST);
  for (;;) {
    take(CORE);
    if (desk.message == DONE) return;
    question q = desk.question;
    nested++;
    uint64_t failure = core.serve(&q);
    desk.failure = failure;
    desk.message = ANSWER;
    give(HOST);
  }
}

typedef struct { uint64_t id; const ec_ref *args; size_t count; uint32_t depth; ec_text name; const ec_text *contexts; void *to; ec_put put; ec_value *out; uint64_t failure; } job;
static void run_force(void *p) { job *j = p; j->failure = host->values.force(host->self, j->id, j->depth, j->out); }
static void run_call(void *p) { job *j = p; j->failure = host->values.call(host->self, j->id, j->args, j->depth, j->out); }
static void run_builtin(void *p) { job *j = p; j->failure = host->builtin(host->self, j->name, 0, j->args, j->count, j->depth, j->out); }
static void run_realise(void *p) { job *j = p; j->failure = host->realise(host->self, j->name, j->contexts, j->count, j->to, j->put); }
uint64_t native_host_force(uint64_t id, uint32_t depth, ec_value *out) { job j = {.id = id, .depth = depth, .out = out}; on_host(run_force, &j); return j.failure; }
uint64_t native_host_call(uint64_t id, const ec_ref *arg, uint32_t depth, ec_value *out) { job j = {.id = id, .args = arg, .depth = depth, .out = out}; on_host(run_call, &j); return j.failure; }
uint64_t native_host_builtin(ec_text name, const ec_ref *args, size_t count, uint32_t depth, ec_value *out) { job j = {.name = name, .args = args, .count = count, .depth = depth, .out = out}; on_host(run_builtin, &j); return j.failure; }
uint64_t native_host_realise(ec_text text, const ec_text *contexts, size_t count, void *to, ec_put put) { job j = {.name = text, .contexts = contexts, .count = count, .to = to, .put = put}; on_host(run_realise, &j); return j.failure; }

/* The main thread of the evaluator, until the end. */
void native_serve(void) {
  for (;;) {
    take(CORE);
    question q = desk.question;
    if (q.what == Q_END) return;
    uint64_t failure = core.serve(&q);
    desk.failure = failure;
    desk.message = ANSWER;
    give(HOST);
  }
}
void native_last_answer(void) { desk.message = ANSWER; desk.failure = 0; give(HOST); }

/* ---- For Nix ---- */

enum { DEAD_NUMBER = 1 };

static uint64_t ask(question q) {
  if (atomic_load(&desk.dead)) return DEAD_NUMBER;
  asked++;
  uint64_t failure;
  if (q.what != Q_END && core.quick(&q, &failure)) return failure;
  crossed++;
  atomic_store(&stopped, 0);
  desk.question = q;
  desk.message = ASK;
  for (;;) {
    give(CORE);
    take(HOST);
    if (atomic_load(&desk.dead)) return DEAD_NUMBER;
    if (desk.message == ANSWER) return desk.failure;
    desk.run(desk.arg);
    if (atomic_load(&desk.dead)) return DEAD_NUMBER;
    desk.message = DONE;
  }
}

static uint64_t f_force(void *s, uint64_t v, uint32_t depth, ec_value *out) { (void)s; return ask((question){.what = Q_FORCE, .id = v, .depth = depth, .out = out}); }
static uint64_t f_call(void *s, uint64_t f, const ec_ref *a, uint32_t depth, ec_value *out) { (void)s; return ask((question){.what = Q_CALL, .id = f, .argument = a, .depth = depth, .out = out}); }
static int f_look(void *s, uint64_t v) { (void)s; return atomic_load(&desk.dead) ? EC_WAITING : core.look(v); }
static ec_text f_name(void *s, uint32_t n) { (void)s; return core.name(n); }
static void f_error(void *s, uint64_t n, ec_error *out) {
  (void)s;
  memset(out, 0, sizeof *out);
  out->status = 1;
  if (n == DEAD_NUMBER) {
    out->error_class = atomic_load(&desk.dead);
    out->text = (ec_text){desk.why, strlen(desk.why)};
  } else core.error(n, out);
}
static uint64_t f_file(void *s, ec_text path, const ec_text *text, uint32_t depth, ec_value *out) { (void)s; return ask((question){.what = Q_FILE, .path = path, .text = text, .depth = depth, .out = out}); }
static void f_source(void *s, uint32_t file, ec_text *path, size_t *size) { (void)s; core.source(file, path, size); }
static void f_forget(void *s) { (void)s; ask((question){.what = Q_FORGET}); }
static void put_count(void *to, void (*put)(void *, ec_text, uint64_t), const char *name, uint64_t n) { put(to, (ec_text){name, strlen(name)}, n); }
static void f_statistics(void *s, void *to, void (*put)(void *, ec_text, uint64_t)) {
  (void)s;
  put_count(to, put, "questions", asked);
  put_count(to, put, "crossed", crossed);
  put_count(to, put, "nested", nested);
  if (!atomic_load(&desk.dead)) put_count(to, put, "bytes", core.count(0)), put_count(to, put, "files", core.count(1));
}
static void f_stop(void *s) { (void)s; atomic_store(&stopped, 1); if (limit) atomic_store(limit, 0); }
static void f_end(void *s) {
  (void)s;
  if (!atomic_load(&desk.dead)) {
    ask((question){.what = Q_END});
    if (!atomic_load(&desk.dead)) { limit = NULL; host = NULL; return; }
  }
  while (atomic_load(&desk.inside)) usleep(20);
}

static const ec_core own = {
  .version = EC_VERSION, .size = sizeof(ec_core),
  .values = {f_force, f_call, f_look, f_name, f_error},
  .file = f_file, .source = f_source, .forget_files = f_forget, .statistics = f_statistics, .stop = f_stop, .end = f_end,
};

uint32_t eval_core_most(void) { return 1; }

__attribute__((visibility("default"))) const ec_core *eval_core_open(const ec_host *the_host, const ec_options *options, char *why, size_t room) {
  const char *no = NULL;
  if (host) no = "there is a core already";
  else if (the_host->version != EC_VERSION || the_host->size != sizeof(ec_host) || options->size != sizeof(ec_options)) no = "another version";
  else if (!__builtin_cpu_supports("avx2") || !__builtin_cpu_supports("bmi2") || !__builtin_cpu_supports("fma")) no = "this processor is too old";
  if (no) { snprintf(why, room, "%s", no); return NULL; }
  host = the_host;
  native_catch_for_host(on_end);
  int error = nixeval_serve(options);
  if (error) { snprintf(why, room, "%s", strerror(error)); host = NULL; return NULL; }
  return &own;
}
