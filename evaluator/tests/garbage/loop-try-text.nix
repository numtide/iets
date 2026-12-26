# Errors with a text of their own that tryEval catches.
# memory 120
builtins.foldl' (
  a: i: a + (if (builtins.tryEval (throw "message number ${toString i} that nobody reads")).success then 1 else 0)
) 0 (builtins.genList (i: i) 3000000)
