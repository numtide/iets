# --strict | a helper compares two sets that differ in the first pair for Nix, and its comparison of another pair never ends
# again order
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split concatStringsSep;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  numbers = genList (i: i) 10000;
  sum = foldl' (a: i: a + i);
  long = k: foldl' (a: _: sum a numbers) k (genList (i: i) 100);
  # More than 64 of these loops: the matcher remembers nothing, so it never ends and needs no memory.
  loops = concatStringsSep "" (genList (_: "(a*)*") 70);
  endless = i: split "${loops}e" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa${toString i}";
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
  side = k: set [ "p" "q" ] (name: if name == "p" then k else endless k);
in
seq (sum 0 numbers) (helpers (set [ "a" "b" "c" ] (name: if name == "a" then side 1 == side 2 else long 1)))
