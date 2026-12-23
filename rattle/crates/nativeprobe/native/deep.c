/* Fills the caller's stack, since C code doesn't test Rattle's limit. */
int probe_deep(int left) {
  volatile char room[4000];
  room[0] = (char)left;
  return left ? probe_deep(left - 1) + room[0] : 0;
}
