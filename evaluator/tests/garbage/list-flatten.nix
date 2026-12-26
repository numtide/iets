# lib.flatten, lib.cartesianProduct, lib.zipLists and lib.imap
# memory 119
let
  lib = import <nixpkgs/lib>;
  tree = depth: if depth == 0 then [ 1 2 3 ] else map (_: tree (depth - 1)) (lib.range 1 7);
  product = lib.cartesianProduct { a = lib.range 1 60; b = lib.range 1 60; c = lib.range 1 60; };
  zipped = lib.zipListsWith (a: b: a + b) (lib.range 1 400000) (lib.range 1 400000);
in
[ (lib.length (lib.flatten (tree 6))) (lib.foldl' (sum: x: sum + x.a * x.b + x.c) 0 product) (lib.foldl' lib.add 0 zipped) (lib.last (lib.imap1 (i: x: i * x) zipped)) ]
