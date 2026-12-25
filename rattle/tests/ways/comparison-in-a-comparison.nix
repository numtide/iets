# --strict --json | long lists are compared inside of other comparisons, and each one can free memory
# often
let
  g = k: builtins.length (builtins.genList (x: { a = x; }) (200 + k));
  l = n: f: builtins.genList (i: if i == n then f else { v = [ (g i) i ]; w = "t${toString i}"; }) 24;
  inner = k: l k 1 == l k 1;
  sets = k: { a = [ 1 2 ]; b = inner k; c = { d = [ ]; }; e = x: x; };
  lists = k: builtins.genList (i: { x = inner i; y = [ i (l i k == l i k) ]; }) 20;
in [
  (lists 1 == lists 1) (lists 1 == lists 2) (lists 1 < [ ]) (builtins.genList (i: g i) 40 < builtins.genList (i: g i) 41)
  ({ a = [ 1 ]; b = lists 3; } == { a = [ 1 ]; b = lists 3; })
  ((sets 1) == (sets 1)) (builtins.elem (lists 1) [ (lists 2) 3 (lists 1) ])
  (builtins.sort (a: b: a < b) (map (k: builtins.genList (i: (i * 7 + k * 5) - (g 0) + g 0) 20) [ 5 3 4 1 2 ]))
  (builtins.filter (a: a == builtins.genList (i: g i) 30) [ (builtins.genList (i: g i) 30) 1 (builtins.genList (i: g i) 31) ] != [ ])
]
