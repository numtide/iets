# all files of a tree: lib.filesystem.listFilesRecursive and readDir
# memory 22
let
  lib = import <nixpkgs/lib>;
  files = lib.filesystem.listFilesRecursive <nixpkgs/nixos/modules>;
  names = map (file: lib.removePrefix (toString <nixpkgs/nixos/modules>) (toString file)) files;
in
[ (builtins.length files) (builtins.hashString "sha256" (toString names)) ]
