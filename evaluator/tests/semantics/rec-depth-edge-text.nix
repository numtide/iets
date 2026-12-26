# --strict --option max-call-depth 10 | toString has a level of its own, which has no place
let f = n: toString (f (n + 1)); in f 0
