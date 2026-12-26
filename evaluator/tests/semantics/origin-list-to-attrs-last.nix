# --strict | as origin-list-to-attrs, for the last element, which has its own set
let
  set = builtins.listToAttrs [
    { name = "a"; value = 1; }
    { name = "b"; value = 2; }
    { name = "c"; value = { d = throw "deep"; }; }
  ];
in
[ set.a set.b set.c.d ]
