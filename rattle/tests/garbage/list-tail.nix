# a recursion over head and tail
# memory 25
let
  inherit (builtins) foldl' genList head tail;
  sum = list: acc: if list == [ ] then acc else sum (tail list) (acc + head list);
in
foldl' (all: i: all + sum (genList (k: k * i) 9000) 0) 0 (genList (i: i) 10)
