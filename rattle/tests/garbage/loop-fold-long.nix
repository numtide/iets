# one long loop that no other thread can help
# memory 605 the first collection is at 512 MB
let waste = n: builtins.foldl' (a: k: a + builtins.length (builtins.genList (x: x + k) 1000)) 0 (builtins.genList (k: k) n);
in waste 60000
