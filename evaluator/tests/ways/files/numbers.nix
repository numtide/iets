let list = builtins.genList (i: i * i) 40; in { inherit list; sum = builtins.foldl' (a: b: a + b) 0 list; }
