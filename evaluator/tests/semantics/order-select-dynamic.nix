# --strict | a.b.${n}: n is evaluated before a.b is forced
let t = builtins.trace; s = t "s" { b = t "b" { c = 1; }; }; in s.b.${t "n" "c"}
