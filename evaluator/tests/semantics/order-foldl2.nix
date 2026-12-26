# --strict | foldl' does not force the start value
let t = builtins.trace; in [ (builtins.foldl' (t "f" (a: b: b)) (throw "nul") (t "list" [ 1 2 ])) (builtins.foldl' (a: b: t "step${toString b}" (a + b)) (t "nul" 0) [ (t "e1" 1) (t "e2" 2) ]) ]
