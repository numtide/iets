# --json --strict | two items need a value that prints a trace, late in the output
let
  w = builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 200000);
  s = { v = builtins.trace "late shared" w; u = 1; };
in
{ a = 1; b = 2; c = builtins.trace "c" s.v; d = s.v + 1; e = builtins.trace "e" 3; f = 4; }
