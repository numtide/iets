# names in their natural order, and sets by one of their attributes
# memory 108
let
  lib = import <nixpkgs/lib>;
  names = lib.genList (i: "package-${toString (i * 7919 - i * 7919 / 5003 * 5003)}-${toString i}.${toString (i * 31)}") 20000;
  natural = lib.naturalSort names;
  records = map (name: { inherit name; size = builtins.stringLength name; }) names;
  by = lib.sortOn (record: record.name) records;
in
[ (builtins.hashString "sha256" (toString natural)) (builtins.hashString "sha256" (toString (map (r: r.name) by))) (lib.length (lib.sort (a: b: a.size < b.size) records)) ]
