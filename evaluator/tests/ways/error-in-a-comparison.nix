# --strict --show-trace | an error, also a caught one, in a comparison that frees memory
# often
# fails
let
  g = k: builtins.length (builtins.genList (x: { a = x; }) (300 + k));
  l = n: f: builtins.genList (i: if i == n then f else [ (g i) i ]) 40;
  try = x: builtins.tryEval x;
in [ (try (l 30 (throw "a") == l 39 1)) (try (l 30 (throw "a") < l 39 1)) (try (builtins.sort (a: b: a < b) [ (l 3 2) (l 3 (throw "q")) (l 3 1) ]))
  (l 38 (throw "end") == l 38 1) ]
