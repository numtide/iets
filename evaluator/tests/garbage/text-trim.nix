# a long text that loses its end, its start and its spaces again and again
# memory 21
let
  lib = import <nixpkgs/lib>;
  text = builtins.concatStringsSep "" (builtins.genList (i: "line ${toString i};\n") 20000);
  step = text: i: lib.removeSuffix ";" (lib.removeSuffix "\n" (lib.removePrefix "line ${toString i};\n" text));
  last = lib.foldl' step text (lib.range 0 1500);
in
[ (builtins.stringLength last) (builtins.hashString "sha256" (lib.trim last)) ]
