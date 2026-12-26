# --strict | order of < > <= >=
let t = builtins.trace; a = x: t "a" x; b = x: t "b" x; in [ (a 1 < b 2) (a 1 > b 2) (a 1 <= b 2) (a 1 >= b 2) (a 1 == b 2) (a 1 != b 2) ]
