# --strict | an error of a dynamic name evaluates the name again, and tryEval does not hide its texts
let
  s = { a = throw "x"; b.c = throw "y"; };
  f = n: s.${builtins.trace "n1 ${n}" n};
  g = n: s.${builtins.trace "n2 ${n}" n}.${builtins.trace "n3 ${n}" "c"};
  h = n: assert f n == builtins.trace "r" 1; 1;
  k = n: assert builtins.trace "l ${n}" 2 == builtins.trace "r ${n}" 1; 1;
  try = x: (builtins.tryEval x).success;
in map try [ (f "a") (g "b") (h "a") (k "1") (f "a" + 1) (g "b") (k "2") (k "3") [ (k "4") ] (builtins.deepSeq [ (g "b") (g "b") ] 1) ]
