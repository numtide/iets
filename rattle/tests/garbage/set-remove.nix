# removeAttrs with one name at a time
# memory 137
let
  inherit (builtins) attrNames foldl' genList length listToAttrs removeAttrs;
  names = genList (i: "name${toString i}") 6000;
  set = listToAttrs (map (name: { inherit name; value = name; }) names);
  small = foldl' (set: name: removeAttrs set [ name ]) set (genList (i: "name${toString (i * 2)}") 2900);
in
length (attrNames small)
