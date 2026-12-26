# caught errors with a trace: a table has them, and the heap has only little
let g = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i - i) 100); in
builtins.foldl' (a: i: a + (if (builtins.tryEval (builtins.addErrorContext "while ${toString i}" (throw "message ${toString i}"))).success then 1 else g 0)) 0 (builtins.genList (i: i) 1000000)
