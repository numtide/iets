# Errors tryEval catches after a deep unwind: what raising one costs.
let
  deep = n: if n == 0 then throw "leaf" else { v = deep (n - 1); }.v;
  caught = i: if (builtins.tryEval (deep 50)).success then 0 else 1;
in
builtins.foldl' (a: i: a + caught i) 0 (builtins.genList (i: i) 5000)
