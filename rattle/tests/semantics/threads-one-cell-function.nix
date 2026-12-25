# --strict | a function is equal to itself only in the same cell. Nothing else here depends on the order
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  f = g; g = x: x;
in builtins.seq warm (builtins.elem f [ g ])
