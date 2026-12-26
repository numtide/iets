# --strict | the error of Nix is the first one in its order, not the first one in time
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  item = i: if i == 60 then builtins.seq (work i) (throw "slow ${toString i}") else if i > 60 then throw "fast ${toString i}" else builtins.trace "item ${toString i}" (work i);
in [ warm (map item [ 1 2 60 61 62 63 ]) (throw "last") ]
