#include <stdint.h>
#include <stdio.h>
#include <string.h>

uint64_t probe_sum(const uint8_t *bytes, size_t count) {
  uint64_t sum = 0;
  for (size_t i = 0; i < count; i++) sum += bytes[i];
  return sum;
}

/* Writes into the caller's buffer, and returns the length. */
size_t probe_greeting(char *to, size_t room, uint32_t number) {
  return (size_t)snprintf(to, room, "hello %u from C", number);
}
