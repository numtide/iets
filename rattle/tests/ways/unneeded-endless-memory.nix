# --json --strict | the same, with much work after it. A thread that goes on without an end needs more memory
# memory threads 1100
# memory race 3500
# memory pauses 3000
# slow
let
  forever = builtins.genericClosure { startSet = [ { key = 0; } ]; operator = e: [ { key = e.key + 1; } ]; };
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
in
[ warm (builtins.tryEval (builtins.deepSeq [ (builtins.seq (work 1) (throw "x")) forever (work 3) ] 1)) (builtins.foldl' (a: i: a + work i) 0 (builtins.genList (x: x) 6000)) ]
