# --strict | tryEval of items that helpers evaluate first; a thunk that failed fails again
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  bad = builtins.seq (work 3) (throw "bad");
  try = x: (builtins.tryEval x).success;
  item = i: try (if builtins.bitAnd i 7 == 0 then bad else work i);
in [ warm (map item (builtins.genList (i: i) 40)) (try bad) (try (builtins.deepSeq [ (work 1) bad (work 2) ] 1)) ]
