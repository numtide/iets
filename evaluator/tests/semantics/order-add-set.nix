# --strict | a + b with a set on the left: coerced (toString called) before b
let t = builtins.trace; in { __toString = _: t "coerce-a" "A"; } + (t "b" "B")
