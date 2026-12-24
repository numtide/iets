# a set from many names: foldl' with //
# memory 32
let
  inherit (builtins) attrNames foldl' genList length;
  set = foldl' (set: i: set // { "name${toString i}" = i; }) { } (genList (i: i) 15000);
in
[ (length (attrNames set)) set.name0 set.name14999 (foldl' (sum: name: sum + set.${name}) 0 (attrNames set)) ]
