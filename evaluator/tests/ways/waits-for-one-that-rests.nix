# --strict | the helper with the first cell has used its part of the memory and rests, and the others never end
# slow
# fails
# again order
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split toJSON tryEval;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  busy = n: foldl' (a: i: a + i) 0 (genList (i: i) n);
  # As in waits-for-a-guess.nix: it never ends.
  loops = builtins.concatStringsSep "" (genList (_: "(a*)*") 70);
  endless = i: split "${loops}e" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
  garbage = n: foldl' (a: i: a + foldl' builtins.add 0 (genList (x: x + i) 1000)) 0 (genList (i: i) n);
  value = name: if name == "a" then seq (garbage 20000) (throw "first") else endless 0;
in
seq loops (helpers (deepSeq (set [ "a" "b" "c" ] value) 1))
