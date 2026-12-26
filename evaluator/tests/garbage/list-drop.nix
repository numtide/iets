# a recursion over lib.head and lib.drop 1, and lib.take of a list that gets longer
# memory 414
let
  lib = import <nixpkgs/lib>;
  sum = list: acc: if list == [ ] then acc else sum (lib.drop 1 list) (acc + lib.head list);
  starts = lib.foldl' (sum: i: sum + lib.last (lib.take i (lib.range 1 3000))) 0 (lib.range 1 3000);
in
[ (sum (lib.range 1 3000) 0) starts ]
