# map, filter, concatMap, partition and groupBy one after the other
# memory 158
let
  inherit (builtins) attrNames concatMap filter foldl' genList groupBy length partition;
  round = sum: i: let
      numbers = genList (k: k * 7 + i) 20000;
      odd = filter (x: x / 2 * 2 != x) numbers;
      pairs = concatMap (x: [ x (x + 1) ]) odd;
      parts = partition (x: x / 3 * 3 == x) pairs;
      groups = groupBy (x: toString (x - x / 50 * 50)) (map (x: x + 1) parts.right);
    in
    sum + length parts.wrong + length (attrNames groups) + length groups."1";
in
foldl' round 0 (genList (i: i) 100)
