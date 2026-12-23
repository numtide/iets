# --strict | a // b: b first, then a
let t = builtins.trace; in (t "a" { x = 1; }) // (t "b" { y = 2; }) // (t "c" { z = 3; })
