# --strict | '?' forces the set BEFORE the name (opposite of select)
let t = builtins.trace; in [
  ({ b = t "b" { c = 1; }; } ? b.${t "n1" "c"})
  (1 ? ${t "n2" "c"})
  ({ } ? x.${t "never" "c"})
]
