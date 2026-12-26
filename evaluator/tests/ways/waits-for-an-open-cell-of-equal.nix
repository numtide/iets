# --strict | the first pair of cells is not equal after some work, and the comparisons of the others never end
# again order
let
  inherit (builtins) seq deepSeq genList foldl' listToAttrs stringLength split concatStringsSep;
  helpers = deepSeq (genList (i: stringLength (toString i)) 1000);
  numbers = genList (i: i) 10000;
  sum = foldl' (a: i: a + i);
  # More than 64 of these loops: the matcher remembers nothing, so it never ends and needs no memory.
  loops = concatStringsSep "" (genList (_: "(a*)*") 70);
  endless = i: split "${loops}e" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa${toString i}";
  long = k: foldl' (a: _: sum a numbers) k (genList (i: i) 100);
  set = names: value: listToAttrs (map (name: { name = "n${name}"; value = value name; }) names);
  side = k: set [ "a" "b" "c" "d" ] (name: if name == "a" then long k else endless k);
in
seq (sum 0 numbers) (helpers (side 1 == side 2))
