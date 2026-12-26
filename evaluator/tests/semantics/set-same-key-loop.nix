# --strict | 20,000 updates of the same name
builtins.foldl' (a: x: a // { v = x; }) { v = 0; w = 1; } (builtins.genList (x: x) 20000)
