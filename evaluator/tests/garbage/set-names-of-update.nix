# A large set with one more name, 100,000 times with another name, and all its values.
# memory 200
let
  base = builtins.listToAttrs (
    builtins.genList (j: {
      name = "k${toString j}";
      value = j;
    }) 1000
  );
in
builtins.foldl' (a: i: a + builtins.length (builtins.attrValues (base // { "z${toString i}" = i; }))) 0 (
  builtins.genList (i: i) 100000
)
