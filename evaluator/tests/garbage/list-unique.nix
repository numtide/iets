# lib.unique, lib.subtractLists and lib.intersectLists
# memory 23
let
  lib = import <nixpkgs/lib>;
  list = lib.genList (i: i * i - i * i / 6007 * 6007) 30000;
  names = map (i: "name${toString i}") list;
in
map builtins.length [ (lib.unique list) (lib.unique names) (lib.subtractLists (lib.range 1 3000) list) (lib.intersectLists list (lib.range 1 3000)) ]
