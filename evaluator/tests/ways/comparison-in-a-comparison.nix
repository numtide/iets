# --strict --json | long lists are compared inside of other comparisons, each one can free memory, and garbage lies before the lists
# often
let
  g = k: builtins.length (builtins.genList (x: { a = x; }) (200 + k));
  before = value: builtins.seq (g 0) value;
  l = n: f: before (builtins.genList (i: if i == n then f else { v = [ (g i) i ]; w = "t${toString i}"; }) 24);
  inner = k: before (l k 1 == l k 1);
  sets = k: before { a = [ 1 2 ]; b = inner k; c = { d = [ ]; }; e = x: x; };
  lists = k: before (builtins.genList (i: { x = inner i; y = [ i (l i k == l i k) ]; }) 20);
  numbers = n: before (builtins.genList (i: g i) n);
in [
  (lists 1 == lists 1) (lists 1 == lists 2) (lists 1 < [ ]) (numbers 40 < numbers 41) (numbers 41 < numbers 40)
  ({ a = [ 1 ]; b = lists 3; } == { a = [ 1 ]; b = lists 3; })
  ((sets 1) == (sets 1)) (builtins.elem (lists 1) [ (lists 2) 3 (lists 1) ])
  (map (list: builtins.elemAt list 1) (builtins.sort (a: b: before (a < b)) (map (k: builtins.genList (i: i * 7 + k * 5 + g 0) 20) [ 5 3 4 1 2 ])))
  (g 1 + (if numbers 30 == numbers 30 then g 2 else 0))
]
