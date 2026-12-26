# --strict | foldl': function, list; the start value is not forced if the function ignores it
let t = builtins.trace; in [ (builtins.foldl' (t "f" (a: b: b)) (throw "nul") (t "list" [ 1 2 ])) (builtins.foldl' (throw "f" ) 1 2) ]
