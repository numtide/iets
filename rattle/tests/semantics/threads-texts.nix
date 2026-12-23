# --strict | with several threads, the traces and warnings of items keep the order of Nix
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  item = i: builtins.trace "item ${toString i}" (if builtins.bitAnd i 3 == 0 then builtins.warn "four ${toString i}" (work i) else work i);
  shared = builtins.trace "shared" (work 7);
in [ warm (builtins.genList item 12) { a = shared + 1; b = [ shared (item 40) ]; } ]
