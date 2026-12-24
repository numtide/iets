# each text of the loop stays in use, and some of them get another end
# memory 401
let
  inherit (builtins) elemAt foldl' genList hashString stringLength;
  step = texts: i: texts ++ [ (elemAt texts i + "line ${toString i}\n") ];
  texts = foldl' step [ "" ] (genList (i: i) 6000);
  other = genList (i: elemAt texts (i * 60) + "another end ${toString i}") 100;
in
map (texts: hashString "sha256" (toString texts)) [ texts other ] ++ map stringLength other
