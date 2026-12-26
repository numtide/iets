# --strict | functions of one cell stay equal, whichever thread made them
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  make = k: let f = x: x + work k; in { a = [ f ]; b = [ f ]; };
  t = make 1;
  use = i: builtins.length (if builtins.bitAnd i 1 == 0 then t.a else t.b) + work i;
in [ warm (t.a == t.b) (map use [ 1 2 3 4 5 6 7 8 ]) (t.a == t.b) ((make 1).a == (make 1).b) ]
