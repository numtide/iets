# --json --strict | an item throws after others have printed a trace
# fails
let
  w = builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 200000);
  item = i: builtins.trace "host ${toString i}" (if i == 7 then throw "seven" else w + i);
in
builtins.listToAttrs (builtins.genList (i: { name = "h${toString (i + 10)}"; value = item i; }) 12)
