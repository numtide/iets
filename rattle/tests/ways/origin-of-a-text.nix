# --strict | the same for the set that `__toString` gives
# fails
# again order
# often
let work = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i) 100); in
toString {
  __toString = self: builtins.listToAttrs [
    { name = "outPath"; value = builtins.genList work 60 ++ [ (throw "x") ]; }
    ({ name = "b"; } // { value = 1; })
  ];
}
