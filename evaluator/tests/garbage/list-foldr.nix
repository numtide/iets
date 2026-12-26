# lib.foldr, lib.fold with sets, and lib.reverseList
# memory 76
let
  lib = import <nixpkgs/lib>;
  list = lib.range 1 3000;
  one = sum: i: sum + lib.length (lib.foldr (x: acc: [ (x + i) ] ++ acc) [ ] list) + lib.head (lib.reverseList (lib.reverseList list));
in
lib.foldl' one 0 (lib.range 1 120)
