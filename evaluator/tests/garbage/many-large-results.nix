# more large results than helpers have room for: the main thread does them one after the other
let
  inherit (builtins) foldl' genList length listToAttrs toString;
  part = i: k: foldl' (a: b: a + length (genList (x: x + a) 400)) (i * k) (genList (b: b) 500);
in
listToAttrs (genList (i: { name = "result${toString i}"; value = genList (part i) 12; }) 120)
