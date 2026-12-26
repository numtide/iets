# the text of many files
# memory 56
let
  lib = import <nixpkgs/lib>;
  inherit (builtins) attrNames concatMap foldl' hashString readDir readFile stringLength;
  root = <nixpkgs/pkgs/by-name>;
  shards = lib.take 300 (attrNames (lib.filterAttrs (_: kind: kind == "directory") (readDir root)));
  packages = concatMap (shard: map (name: root + "/${shard}/${name}/package.nix") (attrNames (readDir (root + "/${shard}")))) shards;
  round = sum: i: foldl' (sum: file: sum + stringLength (readFile file)) sum packages;
in
foldl' round 0 (lib.range 1 3)
