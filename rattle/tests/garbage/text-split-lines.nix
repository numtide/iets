# lines and words of long files, and all of them together again
# memory 84
let
  lib = import <nixpkgs/lib>;
  files = [ <nixpkgs/lib/lists.nix> <nixpkgs/lib/attrsets.nix> <nixpkgs/lib/strings.nix> <nixpkgs/lib/types.nix> ];
  indent = text: lib.concatMapStringsSep "\n" (line: if line == "" then line else "  " + line) (lib.splitString "\n" text);
  words = text: builtins.length (builtins.filter (word: builtins.isString word && word != "") (builtins.split "[ \n]+" text));
  round = i: map (file: let text = indent (indent (builtins.readFile file)); in [ (builtins.hashString "sha256" text) (words text) ]) files;
in
builtins.foldl' (_: i: builtins.deepSeq (round i) (round i)) null (lib.range 1 20)
