# --strict --option max-call-depth 11 | a builtin inside of two operators
let f = n: 1 - (2 * builtins.length (f (n + 1))); in f 0
