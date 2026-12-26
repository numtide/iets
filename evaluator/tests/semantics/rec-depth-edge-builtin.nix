# --strict --option max-call-depth 10 | the call that is one too many is that of a builtin
let f = n: builtins.length (f (n + 1)); in f 0
