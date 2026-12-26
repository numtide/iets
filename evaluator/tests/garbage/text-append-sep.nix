# a text from many short ones: concatStringsSep of the text before and the new part
# memory 25
let
  inherit (builtins) concatStringsSep foldl' genList hashString;
in
map (hashString "sha256") [
  (foldl' (text: i: concatStringsSep "\n" [ text "line ${toString i}" ]) "" (genList (i: i) 20000))
  (foldl' (text: i: concatStringsSep "" [ "(${toString i} " text ")" ]) "" (genList (i: i) 10000))
]
