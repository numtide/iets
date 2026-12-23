# --strict | partial application
let f = a: b: a; p = f 1; q = builtins.add 1; in [ (p == p) ([ p ] == [ p ]) ([ (f 1) ] == [ (f 1) ]) ([ q ] == [ q ]) (builtins.typeOf p) (builtins.isFunction q) ]
