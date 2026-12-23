# --json --strict | one item is a number that comes from a long list
let
  w = builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 200000);
  item = i: if i == 7 then builtins.length (builtins.genList (x: x) 1000) else w + i;
in
builtins.listToAttrs (builtins.genList (i: { name = "h${toString (i + 10)}"; value = item i; }) 12)
