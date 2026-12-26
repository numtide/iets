# --strict | the first cell throws after some work, tryEval catches it, and the others never end
# again order
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split toJSON tryEval;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  busy = n: foldl' (a: i: a + i) 0 (genList (i: i) n);
  text = foldl' (a: _: a + a) "aaaaaaaaaaaaaaaa" (genList (i: i) 14);
  endless = i: split "[^b]*[^c]*[^d]*e" text;
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
  sides = set [ "a" "b" "c" "d" ] (name: if name == "a" then seq (busy 1000000) (builtins.trace "a" (throw "first")) else endless 0);
in
seq text (helpers (tryEval (deepSeq sides 1)))
