# large results of one set: helpers evaluate the later ones, and a collection waits for them
# memory 1024 helpers have several large results at the same time, and a collection waits for them
let
  inherit (builtins) foldl' genList length listToAttrs toString;
  # Two sets of the same names, and the last values differ.
  options = i: listToAttrs (genList (k: { name = "option${toString k}"; value = foldl' (a: b: a + b * k) i (genList (x: x) 300); }) 40);
  part = i: k: foldl' (a: b: a + length (genList (x: x + a) 400)) (i * k) (genList (b: b) 700);
  result = i: {
    parts = genList (part i) 60;
    same = options i == options i;
    different = options i == options (i + 1);
  };
in
listToAttrs (genList (i: { name = "result${toString (i * 7)}"; value = result i; }) 14)
