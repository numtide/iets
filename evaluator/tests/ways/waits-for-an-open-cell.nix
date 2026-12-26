# --strict | a helper needs the first cell for its error, and the others never end
# fails
# again order
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split toJSON tryEval;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  busy = n: foldl' (a: i: a + i) 0 (genList (i: i) n);
  text = foldl' (a: _: a + a) "aaaaaaaaaaaaaaaa" (genList (i: i) 14);
  endless = i: split "[^b]*[^c]*[^d]*e" text;
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
in
seq text (helpers (set [ "a" "b" "c" "d" ] (name: if name == "a" then seq (busy 1000000) (throw "first") else endless 0)))
