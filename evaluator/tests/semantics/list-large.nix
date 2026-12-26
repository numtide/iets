# --strict | lists over 2^16 items; concat, elemAt, last item
let l = builtins.genList (x: x) 70000; in [ (builtins.length (l ++ l)) (builtins.elemAt (l ++ [ "end" ]) 70000) (builtins.length (builtins.concatLists [ l [ ] l ])) (builtins.foldl' (a: b: a + b) 0 l) ]
