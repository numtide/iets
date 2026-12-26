# --strict | values that no computer can hold, after an item that fails, so nobody needs them
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  text = builtins.foldl' (a: b: a + a) "x${toString (work 9)}" (builtins.genList (x: x) 60);
  items = builtins.genList (x: x) 4000000000;
in [ warm (builtins.tryEval (builtins.deepSeq [ (work 1) (throw "x") items (work 3) text ] 1)) (builtins.genList work 50) ]
