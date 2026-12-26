# --json --strict | a name of a name of a cell: a collection keeps the cell, and all of them stay the same
# often
# again order
let
  garbage = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i - i) 30);
  f = x: x;
  id = y: y;
  two = i: let z = id f; y1 = z; y2 = z; x1 = y1; x2 = y2; in
    builtins.seq x1 (builtins.seq x2 (builtins.seq (garbage i) [ ([ x1 ] == [ x2 ]) (builtins.seq (garbage 2) ([ x2 ] == [ x1 ])) ]));
  three = i: let z = id f; y1 = z; y2 = z; x1 = y1; x2 = y2; w1 = x1; w2 = x2; other = id f; in
    builtins.seq w1 (builtins.seq w2 (builtins.seq other (builtins.seq (garbage i) [ ([ w1 ] == [ w2 ]) ([ w1 ] == [ other ]) (builtins.seq (garbage 2) ([ w2 ] == [ w1 ])) ])));
in [ (builtins.genList two 8) (builtins.genList three 8) ]
