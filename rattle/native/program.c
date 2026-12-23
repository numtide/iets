/* Runs a program and waits for its end. A negative result is minus an error number. */
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>

extern char **environ;

static size_t count(char *const list[]) {
  size_t length = 0;
  while (list[length]) length++;
  return length;
}

static int has_name_of(char *const list[], const char *variable) {
  size_t length = strcspn(variable, "=") + 1;
  while (*list && strncmp(*list, variable, length)) list++;
  return *list != NULL;
}

/* `extra` has more variables, NAME=VALUE. They replace those of the environment. */
int native_run(char *const argv[], char *const extra[], const char *input, const char *output) {
  size_t used = count(extra);
  char **variables = malloc((used + count(environ) + 1) * sizeof *variables);
  if (!variables) return -ENOMEM;
  memcpy(variables, extra, used * sizeof *variables);
  for (char **old = environ; *old; old++)
    if (!has_name_of(extra, *old)) variables[used++] = *old;
  variables[used] = NULL;
  posix_spawn_file_actions_t files;
  int error = posix_spawn_file_actions_init(&files);
  if (!error) error = posix_spawn_file_actions_addopen(&files, 0, input, O_RDONLY, 0);
  if (!error) error = posix_spawn_file_actions_addopen(&files, 1, output, O_WRONLY | O_CREAT | O_TRUNC, 0600);
  if (!error) error = posix_spawn_file_actions_addopen(&files, 2, "/dev/null", O_WRONLY, 0);
  pid_t child;
  if (!error) error = posix_spawnp(&child, argv[0], &files, NULL, argv, variables);
  posix_spawn_file_actions_destroy(&files);
  free(variables);
  if (error) return -error;
  int status;
  while (waitpid(child, &status, 0) < 0)
    if (errno != EINTR) return -errno;
  return WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
}
