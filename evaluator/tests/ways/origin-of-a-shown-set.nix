# --json --strict | an error tells where an attribute is, and nothing else needs its set any more
# fails
# again order
# often
let work = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i) 100); in
builtins.listToAttrs [
  { name = "outPath"; value = builtins.genList work 60 ++ [ (throw "x") ]; }
  ({ name = "b"; } // { value = 1; })
]
