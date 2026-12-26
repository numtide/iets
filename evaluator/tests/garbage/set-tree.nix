# a deep tree of sets: lib.mapAttrsRecursive, lib.collect and lib.attrByPath
# memory 218
let
  lib = import <nixpkgs/lib>;
  tree = depth: if depth == 0 then { value = 1; type = "leaf"; } else lib.genAttrs [ "a" "b" "c" "d" "e" "f" ] (_: tree (depth - 1));
  big = tree 7;
  named = lib.mapAttrsRecursive (path: value: if lib.last path == "value" then lib.concatStringsSep "." path else value) big;
  leaves = lib.collect (x: x ? type && x.type == "leaf") named;
in
[ (lib.length leaves) (lib.last leaves).value (builtins.hashString "sha256" (toString (map (x: x.value) leaves))) (lib.attrByPath [ "a" "b" "c" "d" "e" "f" "a" "value" ] null named) ]
