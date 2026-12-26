# --strict --option max-call-depth 10 | a builtin with a value is a call, too
let f = n: if builtins.isInt n then f (n + 1) else 0; in f 0
