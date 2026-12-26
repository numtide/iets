# each list of the loop stays in use, and some of them get another end
# memory 20
let
  inherit (builtins) elemAt foldl' genList length;
  lists = genList (i: if i == 0 then [ ] else elemAt lists (i - 1) ++ [ i ]) 7000;
  other = genList (i: elemAt lists (i * 70) ++ [ "end" i ]) 100;
  sum = list: foldl' (a: b: if builtins.isInt b then a + b else a) 0 list;
in
builtins.deepSeq (genList (i: length (elemAt lists i)) 7000) [ (sum (map sum lists)) (map sum other) ]
