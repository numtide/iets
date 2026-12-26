# --strict | == of sets whose values throw or are equal: tryEval catches one of the errors, so the order of the names does not count
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  s = k: { zz = work k; b = [ k "b" ]; m = { x = work k; }; };
  one = k: s k // { c = throw "c ${toString k}"; };
  two = k: one k // { a = assert k == 0; 1; d = { e = throw "d"; }; };
  is_equal = a: b: (builtins.tryEval (a == b)).success;
in [ warm (is_equal (s 1) (s 1)) (is_equal (one 1) (one 1)) (is_equal (one 1) (one 2 // { zz = work 1; b = [ 1 "b" ]; m.x = work 1; })) (is_equal (two 1) (two 1))
  (is_equal { x = one 3; } { x = one 3; }) (is_equal [ 1 (two 3) ] [ 1 (two 3) ]) ]
