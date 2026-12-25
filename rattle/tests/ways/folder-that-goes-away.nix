# --strict | the order of names that only a folder made, when nothing has the names of the folder any more
# fails
# often
# again order
let
  inherit (builtins) attrNames foldl' genList length listToAttrs readDir seq;
  work = k: foldl' (a: i: a + i) k (genList (i: i - i) 25);
  count = length (attrNames (readDir <nixpkgs/lib>)) + length (attrNames (readDir <nixpkgs/lib/systems>));
  # Nix goes through a set in the order in which the names came to exist.
  fails = names: listToAttrs (map (name: { inherit name; value = throw "${name} is the first"; }) names);
in
seq count (seq (foldl' (a: i: a + work i) 0 (genList (i: i) 200)) (fails [ "types.nix" "parse.nix" "modules.nix" "attrsets.nix" "strings.nix" ]))
