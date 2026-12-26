# --strict | with: the set is forced at the first use only; inner first; a set without the name goes on to the outer one
let t = builtins.trace; in with t "outer" { x = 1; y = 2; }; with t "inner" { x = 3; }; [ x y x ]
