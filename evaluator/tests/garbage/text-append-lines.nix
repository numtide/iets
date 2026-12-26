# a file line by line, with an interpolation in place of +
# memory 22
let
  lines = builtins.foldl' (text: i: "${text}export VAR_${toString i}=${toString (i * i)}\n") "" (builtins.genList (i: i) 20000);
in
builtins.hashString "sha256" lines
