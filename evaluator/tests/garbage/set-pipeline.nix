# mapAttrs, filterAttrs, listToAttrs, attrValues and intersectAttrs one after the other
# memory 122
let
  lib = import <nixpkgs/lib>;
  start = lib.genAttrs (map (i: "name${toString i}") (lib.range 1 3000)) lib.stringLength;
  round = sum: i: let
      more = lib.mapAttrs (name: value: { inherit name value; size = value * i; }) start;
      few = lib.filterAttrs (name: item: item.size / 2 * 2 == item.size || item.value == 7) more;
      named = lib.mapAttrs' (name: item: lib.nameValuePair "x-${name}" item.size) few;
      both = builtins.intersectAttrs start (named // more);
    in
    sum + lib.foldl' lib.add 0 (lib.attrValues named) + lib.length (lib.attrNames both);
in
lib.foldl' round 0 (lib.range 1 150)
