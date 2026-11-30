let
  check = n: f:
    let
      earlier = toString n;
      later = toString (n + 1);
      fields = a: b: builtins.listToAttrs [
        { name = earlier; value = a; }
        { name = later; value = b; }
      ];
      compare = x: fields x (throw "compared the wrong field");
    in builtins.seq (f later (fields 0 0)) (builtins.tryEval (compare 0 == compare 1)).success;
in [
  (check 97532600 builtins.getAttr)
  (check 97532602 builtins.hasAttr)
  (check 97532604 (name: set: builtins.catAttrs name (builtins.seq set [set])))
]
