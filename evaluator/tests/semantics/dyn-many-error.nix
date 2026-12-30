# --strict | a name that fails, and a name that is no text, between other names
let
  inherit (builtins) attrNames foldl' genList length toString tryEval;
  make = i: n: { x = 1; "a${toString i}" = i; "b${toString i}" = 2; ${n} = 3; "c${toString i}" = 4; };
in
[
  (foldl' (n: i: n + length (attrNames (make i "z"))) 0 (genList (i: i) 9000))
  (tryEval (length (attrNames (make 1 (throw "no")))))
  (make 1 2)
]
