# import of many files
# memory 46
let
  lib = import <nixpkgs/lib>;
  files = lib.filter (lib.hasSuffix ".nix") (map toString (lib.filesystem.listFilesRecursive <nixpkgs/nixos/modules>));
  types = lib.groupBy (file: let result = builtins.tryEval (builtins.typeOf (import file)); in if result.success then result.value else "error") files;
in
lib.mapAttrs (_: lib.length) types
