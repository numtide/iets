# many texts that `replaceStrings` makes again
# memory 605 the first collection is at 512 MB
let
  text = i: builtins.concatStringsSep "," (map toString (builtins.genList (x: x + i) 1000));
  length = i: builtins.stringLength (builtins.replaceStrings [ "1" ] [ "22" ] (text i));
in
builtins.foldl' (sum: i: sum + length i) 0 (builtins.genList (i: i) 15000)
