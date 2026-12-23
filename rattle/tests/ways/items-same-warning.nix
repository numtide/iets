# --json --strict | each item gives the same warning
let
  w = builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 200000);
in
builtins.listToAttrs (builtins.genList (i: { name = "h${toString i}"; value = builtins.warn "the same" (w + i); }) 12)
