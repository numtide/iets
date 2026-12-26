# --strict | a partial application does not evaluate its arguments; the last call does, in the order of the builtin
let t = builtins.trace; f = builtins.hasAttr (t "name" "a"); in builtins.seq f (t "after" (f (t "set" { a = 1; })))
