# --strict | the values of a set with computed names make much garbage in helpers, and Nix needs all of them
# slow
# again order
# memory threads 1100
# memory race 1700
# memory pauses 1700
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split toJSON tryEval;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  busy = n: foldl' (a: i: a + i) 0 (genList (i: i) n);
  text = foldl' (a: _: a + a) "aaaaaaaaaaaaaaaa" (genList (i: i) 14);
  endless = i: split "[^b]*[^c]*[^d]*e" text;
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
  garbage = n: foldl' (a: i: a + foldl' builtins.add 0 (genList (x: x + i) 1000)) 0 (genList (i: i) n);
in
helpers (set [ "a" "b" "c" "d" "e" "f" "g" "h" ] (name: garbage 30000))
