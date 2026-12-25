# The names of many small sets: each set has a name of its own, so it has a list of names of its own.
# memory 330
builtins.foldl' (a: i: a + builtins.length (builtins.attrNames { "u${toString i}" = 1; b = 2; })) 0 (
  builtins.genList (i: i) 2000000
)
