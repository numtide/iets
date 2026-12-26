# --xml --strict | the output as XML, with texts whose order is not known at once
# again order
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  all = x: map (i: { c = builtins.trace "item ${toString i}" (work i); }) [ 1 2 3 4 5 6 7 8 ];
in
builtins.seq warm [ (all 1 == all 1) (all 2) ]
