# --strict | the last of many dynamic names is one that the literal has already
let
  inherit (builtins) attrNames foldl' genList length toString;
  make = i: n: {
    x = 1;
    "a${toString i}" = i;
    "b${toString i}" = 2;
    ${n} = 3;
  };
in
foldl' (n: i: n + length (attrNames (make i "z"))) 0 (genList (i: i) 9000) + length (attrNames (make 1 "x"))
