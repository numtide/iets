# --strict | the main thread is deep when it uses items that need many calls, and a helper has done them
# fails
# again order
let
  inherit (builtins) concatLists foldl' genList length;
  down = n: if n == 0 then 0 else 1 + down (n - 1);
  items = genList (i: down (2500 + i)) 300;
  at = n: if n == 0 then length (concatLists [ [ ] (map (x: x) items) ]) + foldl' (a: b: a + b) 0 items else 1 + at (n - 1);
in toString [ (at 8000) items ]
