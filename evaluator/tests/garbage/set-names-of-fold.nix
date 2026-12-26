# A set that grows by one name in each step, and each step reads all values.
# memory 310
(builtins.foldl'
  (a: i: {
    s = a.s // {
      "k${toString i}" = i;
    };
    n = a.n + builtins.length (builtins.attrValues a.s);
  })
  {
    s = { };
    n = 0;
  }
  (builtins.genList (i: i) 15000)
).n
