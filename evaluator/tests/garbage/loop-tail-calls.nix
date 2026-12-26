# sets and texts in a function that calls itself
let
  last = n: state: if n == 0 then state else last (n - 1) { v = n; text = "x${toString n}y"; };
in
builtins.foldl' (sum: i: sum + (last 5000 { }).v) 0 (builtins.genList (i: i) 3000)
