# --strict --show-trace | the positions of a trace are right after collections in the same call
# often
# fails
let
  mixed = i: builtins.listToAttrs [ { name = "a"; value = i; } ({ name = "b"; } // { value = i + 1; }) ];
  many = k: builtins.foldl' (a: i: a + (mixed i).b) k (builtins.genList (i: i) 300);
  s = x: builtins.listToAttrs [
    { name = "__toString"; value = self: [ (many 1) (many 2) x ]; }
    ({ name = "c"; } // { value = 1; }) ];
in toString (s (s (throw "x")))
