# Errors with a context that tryEval catches, and some garbage for each one.
# memory 95
let
  sum = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i - i) 30);
  one = i: builtins.tryEval (builtins.addErrorContext "while ${toString i}" (throw "message ${toString i}"));
in
builtins.foldl' (a: i: a + (if (one i).success then 1 else sum 0)) 0 (builtins.genList (i: i) 1000000)
