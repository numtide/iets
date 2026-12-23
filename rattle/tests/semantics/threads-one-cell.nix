# --strict | elem and == on a cell that two names share: only a function or a NaN shows the difference
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  a = b; b = { x = work 1; }; f = g; g = x: x; h = i; i = { y = x: x; };
  l = [ a b ]; same = xs: x: builtins.elem x xs;
in [ warm (same [ b ] a) (same [ a ] b) (l == [ b a ]) (same [ g ] f) ([ h ] == [ i ]) ([ h f ] == [ h f ]) ]
