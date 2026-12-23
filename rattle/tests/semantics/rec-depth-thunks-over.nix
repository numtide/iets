# --strict | a chain of 5,000,000 thunks ends with a clear error or a result, never with a signal
(builtins.foldl' (a: x: { v = a.v + 1; }) { v = 0; } (builtins.genList (x: x) 5000000)).v
