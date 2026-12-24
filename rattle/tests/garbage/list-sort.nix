# sort with a function of the program, and with builtins.lessThan
# memory 73
let
  inherit (builtins) elemAt foldl' genList lessThan sort;
  numbers = foldl' (state: i: { last = (state.last * 16807 + i) - (state.last * 16807 + i) / 2147483647 * 2147483647; list = [ state.last ] ++ state.list; }) { last = 42; list = [ ]; } (genList (i: i) 3000);
  many = builtins.concatMap (n: genList (i: n - n / (i + 2) * (i + 2)) 30) numbers.list;
  sorted = [ (sort lessThan many) (sort (a: b: a > b) many) (sort (a: b: toString a < toString b) many) ];
in
map (list: map (elemAt list) [ 0 1000 40000 89999 ]) sorted
