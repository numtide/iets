# hashes and conversions of many small texts
# memory 233
let
  inherit (builtins) convertHash foldl' genList hashString substring;
  one = last: i: let
      hash = hashString "sha256" "${last}${toString i}";
    in
    substring 0 20 (convertHash { inherit hash; hashAlgo = "sha256"; toHashFormat = "sri"; }) + hashString "md5" hash;
in
foldl' one "" (genList (i: i) 400000)
