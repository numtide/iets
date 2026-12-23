# --strict | ?: and select on the result of //: right side first, values stay lazy
let t = builtins.trace; in [ (((t "l" { x = 1; }) // (t "r" { y = 1; })) ? y) (((t "l2" { x = t "x" 1; }) // (t "r2" { y = t "y" 1; })).x) ]
