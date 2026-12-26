# --strict | the texts of a name that the trace of an error evaluates again
let s = { a.b = 1 + "a"; }; f = n: s.${builtins.trace "n1" n}.${builtins.trace "n2" "b"}; in f "a"
