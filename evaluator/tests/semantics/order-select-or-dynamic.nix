# --strict | with 'or': a name is evaluated before the value under it is forced; a non-set base still evaluates the name
let t = builtins.trace; in [
  ({ b = t "b" { c = 1; }; }.b.${t "n1" "c"} or 0)
  ((1).${t "n2" "c"} or 2)
  ({ }.x.${t "never" "c"} or 3)
]
