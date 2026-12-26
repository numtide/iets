# a sort with filter and ++, as in many lessons
# memory 37
let
  inherit (builtins) elemAt filter foldl' genList head length tail;
  sort = list: if length list < 2 then list else let
      pivot = head list;
      rest = tail list;
    in
    sort (filter (x: x < pivot) rest) ++ [ pivot ] ++ sort (filter (x: x >= pivot) rest);
  numbers = genList (i: i * 7919 - i * 7919 / 100003 * 100003) 60000;
in
map (elemAt (sort numbers)) [ 0 1 30000 59999 ]
