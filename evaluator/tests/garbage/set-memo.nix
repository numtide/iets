# a set that refers to itself, with 50,000 names
# memory 30
let
  inherit (builtins) genList listToAttrs;
  mod = a: b: a - a / b * b;
  steps = listToAttrs (genList (i: { name = "n${toString i}"; value = if i < 2 then 0 else 1 + steps."n${toString (if mod i 2 == 0 then i / 2 else i - 1)}"; }) 50000);
in
builtins.foldl' (a: b: a + b) 0 (builtins.attrValues steps)
