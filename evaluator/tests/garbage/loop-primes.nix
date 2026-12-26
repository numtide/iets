# a sieve with filter, and a table that refers to itself
# memory 23
let
  inherit (builtins) elemAt filter foldl' genList head length tail;
  sieve = list: if list == [ ] then [ ] else [ (head list) ] ++ sieve (filter (x: x - x / head list * head list != 0) (tail list));
  table = genList (n: if n < 2 then n else (elemAt table (n - 1) + elemAt table (n - 2)) - (elemAt table (n - 1) + elemAt table (n - 2)) / 1000007 * 1000007) 30000;
  total = foldl' (a: b: a + b) 0 table;
in
[ (length (sieve (genList (i: i + 2) 30000))) total ]
