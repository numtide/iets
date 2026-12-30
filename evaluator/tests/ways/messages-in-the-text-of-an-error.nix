# --strict --show-trace | the names of an error have messages, and the first helper starts there: each one comes one time
# fails
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 300); x = { a = throw "x"; }; in
x.a.${builtins.trace "one" "b"}.${builtins.deepSeq (builtins.genList work 50) (builtins.trace "two" "c")}
