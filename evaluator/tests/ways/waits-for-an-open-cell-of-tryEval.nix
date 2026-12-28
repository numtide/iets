# --strict | the first cell throws after some work, tryEval catches it, and the others never end
# again order
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split toJSON tryEval;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  busy = n: foldl' (a: i: a + i) 0 (genList (i: i) n);
  # As in waits-for-a-guess.nix: it never ends.
  loops = builtins.concatStringsSep "" (genList (_: "(a*)*") 70);
  endless = i: split "${loops}e" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
  sides = set [ "a" "b" "c" "d" ] (name: if name == "a" then seq (busy 1000000) (builtins.trace "a" (throw "first")) else endless 0);
in
seq loops (helpers (tryEval (deepSeq sides 1)))
