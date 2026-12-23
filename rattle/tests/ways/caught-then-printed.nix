# --json --strict | a trace shows which values are not evaluated after a caught error
# again order
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  a = work 7; b = work 8;
  l = builtins.genList (i: work (i + 9)) 40;
  r = builtins.tryEval (builtins.deepSeq ([ (builtins.seq (work 1) (throw "x")) a b ] ++ l) 1);
in builtins.seq warm (builtins.seq r.success (builtins.seq (builtins.foldl' (x: i: x + work i) 0 (builtins.genList (x: x) 300)) (builtins.trace { inherit l a b; } 1)))
