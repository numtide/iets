# a recursion that puts an item before the list of the others
# memory 41
let
  go = i: if i == 9000 then [ ] else [ i ] ++ go (i + 1);
in
builtins.foldl' (sum: i: sum + builtins.length (go i)) 0 (builtins.genList (i: i) 40)
