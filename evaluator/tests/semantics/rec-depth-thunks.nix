# --strict | a chain of 30,000 thunks without calls is NOT limited by max-call-depth
(builtins.foldl' (a: x: { v = a.v + 1; }) { v = 0; } (builtins.genList (x: x) 30000)).v
