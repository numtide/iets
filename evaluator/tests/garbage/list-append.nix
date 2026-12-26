# a list from many items: foldl' with ++
# memory 20
let
  list = builtins.foldl' (list: i: list ++ [ (i * 2) ]) [ ] (builtins.genList (i: i) 30000);
in
[ (builtins.length list) (builtins.foldl' (a: b: a + b) 0 list) ]
