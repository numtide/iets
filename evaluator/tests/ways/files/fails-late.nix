let
  g = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i - i) 300);
  items = map (i: { a = g i; }) (builtins.genList (i: i) 20);
in
builtins.deepSeq items (throw "x${toString (builtins.length (builtins.sort (a: b: g a < g b) (map (x: x.a) items)))}")
