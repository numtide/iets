# --strict | the same dynamic name again, after many other sets, and with other names between them
let
  inherit (builtins) attrNames foldl' genList length toString;
  make = i: n: { x = 1; "a${toString i}" = i; ${null} = 1; "b${toString i}" = 2; ${n} = 3; "c${toString i}" = 4; };
in
foldl' (n: i: n + length (attrNames (make i "z"))) 0 (genList (i: i) 9000) + length (attrNames (make 1 "a1"))
