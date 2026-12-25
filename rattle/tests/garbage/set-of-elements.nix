# 18 million sets from `listToAttrs`, more than the table of positions can have
# memory 605 the first collection is at 512 MB
let
  one = i: (builtins.listToAttrs [ { name = "a"; value = i; } ({ name = "b"; } // { value = 1; }) ]).a;
  many = k: builtins.foldl' (sum: i: sum + one i) 0 (builtins.genList (i: i) 10000);
in
builtins.foldl' (sum: k: sum + many k) 0 (builtins.genList (k: k) 1800)
