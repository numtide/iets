/* A plugin for qemu-user that counts how often each instruction runs. `count.py` builds and uses it.
 * perf cannot do this here: its samples of `instructions:u` gave the interpreter loop 1,082 M of its 1,688 M instructions. */
#include <qemu-plugin.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

struct block { struct block *next; qemu_plugin_u64 count; size_t size; uint64_t at[]; };
enum { MOST = 1 << 21 };
static struct block *all;
static const char *out;
static struct qemu_plugin_scoreboard *board;
static size_t used;

static void on_block(struct qemu_plugin_tb *tb, void *data) {
  (void)data;
  size_t size = qemu_plugin_tb_n_insns(tb);
  struct block *block = malloc(sizeof *block + size * 8);
  if (!block || used == MOST) abort();
  *block = (struct block){.next = all, .size = size, .count = {.score = board, .offset = 8 * used++}};
  for (size_t i = 0; i < size; i++) block->at[i] = qemu_plugin_insn_vaddr(qemu_plugin_tb_get_insn(tb, i));
  all = block;
  qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(tb, QEMU_PLUGIN_INLINE_ADD_U64, block->count, 1);
}

static void at_exit(void *data) {
  (void)data;
  FILE *file = fopen(out, "w");
  if (!file) abort();
  fprintf(file, "%lx 0\n", (unsigned long)qemu_plugin_start_code());
  for (struct block *block = all; block; block = block->next) {
    unsigned long count = qemu_plugin_u64_sum(block->count);
    for (size_t i = 0; count && i < block->size; i++) fprintf(file, "%lx %lu\n", (unsigned long)block->at[i], count);
  }
  fclose(file);
}

QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id, const qemu_info_t *info, int argc, char **argv) {
  (void)info;
  if (argc != 1 || strncmp(argv[0], "out=", 4)) return 1;
  out = strdup(argv[0] + 4);
  board = qemu_plugin_scoreboard_new(8 * (size_t)MOST);
  qemu_plugin_register_vcpu_tb_trans_cb(id, on_block, NULL);
  qemu_plugin_register_atexit_cb(id, at_exit, NULL);
  return 0;
}
