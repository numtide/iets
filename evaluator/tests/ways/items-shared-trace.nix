# --json --strict | each item needs one value that prints a trace, and prints its own
let
  w = builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 200000);
  s = builtins.trace "shared" { v = w; };
in
builtins.listToAttrs (builtins.genList (i: { name = "h${toString i}"; value = builtins.trace "host ${toString i}" (s.v + i); }) 12)
