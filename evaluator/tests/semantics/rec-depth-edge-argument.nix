# --strict --option max-call-depth 11 | the call that is one too many is in the argument of a builtin
let f = n: builtins.length (f (n + 1)); in f 0
