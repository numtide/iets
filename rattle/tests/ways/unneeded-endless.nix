# --json --strict | an item throws, and after it is a computation without an end
let
  forever = builtins.genericClosure { startSet = [ { key = 0; } ]; operator = e: [ { key = e.key + 1; } ]; };
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
in
[ warm (builtins.tryEval (builtins.deepSeq [ (work 1) (throw "x") forever (work 3) ] 1)) (work 5) ]
