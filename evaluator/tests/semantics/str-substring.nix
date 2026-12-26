# --strict | substring edges
let s = "hello"; b = builtins.substring; in [ (b 1 3 s) (b 0 (-1) s) (b 10 1 s) (b 5 1 s) (b 3 100 s) (b 0 0 s) (b 0 2 { outPath = "path"; }) ]
