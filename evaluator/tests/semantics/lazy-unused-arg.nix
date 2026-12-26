# --strict | errors in unused arguments, attributes, list items and let names stay silent
let f = x: 1; g = { a, b ? throw "b" }: a; bad = throw "bad"; in [ (f (throw "x")) (f (1 + { })) (g { a = 2; }) (builtins.length [ (throw "i") bad ]) (builtins.attrNames { q = throw "q"; }) ({ a = 1; b = bad; }.a) ]
