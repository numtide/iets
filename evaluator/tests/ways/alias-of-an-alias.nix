# --json --strict | a value that only an alias of an alias keeps, over collections
# often
let g = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i - i) 30);
  f = x: x; id = y: y;
  one = i: let z = id f; y1 = z; y2 = z; x1 = y1; x2 = y2; in builtins.seq x1 (builtins.seq x2 (builtins.seq (g i) [ ([ x1 ] == [ x2 ]) (builtins.seq (g 2) ([ x2 ] == [ x1 ])) ]));
in builtins.genList one 5
