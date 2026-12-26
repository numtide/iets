# a recursion that puts a line before the text of the others
# memory 33
let
  go = i: if i == 8000 then "" else "line ${toString i}\n" + go (i + 1);
in
builtins.hashString "sha256" (toString (builtins.genList (_: go 0) 12))
