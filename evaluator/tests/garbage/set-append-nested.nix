# lib.recursiveUpdate and lib.foldAttrs with many small sets
# memory 42
let
  lib = import <nixpkgs/lib>;
  small = i: { services."service${toString (i - i / 100 * 100)}"."option${toString i}" = i; users.users."user${toString i}".uid = i; };
  all = lib.foldl' lib.recursiveUpdate { } (lib.genList small 1000);
  sums = lib.foldAttrs (item: acc: item + acc) 0 (lib.genList (i: { a = i; "b${toString (i - i / 10 * 10)}" = 1; }) 1000);
in
[ (lib.length (lib.attrNames all.users.users)) (lib.length (lib.attrNames all.services.service7)) sums ]
