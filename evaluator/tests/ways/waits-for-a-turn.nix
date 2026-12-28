# --strict | more helpers than turns: the one that the main thread waits for needs a turn, and the others never end
# again order
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split toJSON tryEval;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  busy = n: foldl' (a: i: a + i) 0 (genList (i: i) n);
  # As in waits-for-a-guess.nix: it never ends.
  loops = builtins.concatStringsSep "" (genList (_: "(a*)*") 70);
  endless = i: split "${loops}e" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
  shared = n: seq (busy (300000 + n)) 1;
  names = n: genList (i: "z${toString i}") n ++ [ "b" "a" ];
  value = cell: name: seq cell (if name == "a" then busy 300000 else if name == "b" then throw "first" else endless 0);
in
seq loops (helpers (map (n: tryEval (toJSON (set (names n) (value (shared n))))) [ 14 17 22 40 60 ]))
