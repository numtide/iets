# --strict | another attribute decides the comparison of two sets whose lists contain themselves
let
  a = [ a ];
  b = [ b ];
  set = i: list: { x = i; y = list; };
in builtins.deepSeq [ a b ] (map (i: set i a == set (i + 1) b) [ 1 2 3 ])
