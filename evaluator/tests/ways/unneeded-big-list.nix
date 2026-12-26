# --json --strict | an item throws, and after it is a list that no computer can hold
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  big = builtins.genList (x: x) 4000000000;
in
[ warm (builtins.tryEval (builtins.deepSeq [ (builtins.seq (work 1) (throw "x")) big (work 3) ] 1)) (builtins.deepSeq (builtins.genList work 2000) 7) ]
