# --json --strict | a value that is forgotten and made again prints its trace once
let
  pad = k: builtins.genList (i: { x = i; y = i + k; }) 300000;
  burn = k: builtins.length (builtins.filter (e: e.y > 5) (pad k));
  s = builtins.trace "made s" { v = builtins.trace "made v" [ 1 2 ]; w = builtins.trace "made w" [ 3 ]; };
in { a = burn 1 + builtins.length s.v; b = burn 2; c = burn 3; d = burn 4; e = burn 5; f = builtins.length s.v; g = burn 6; h = burn 7; z = s.w ++ s.v; }
