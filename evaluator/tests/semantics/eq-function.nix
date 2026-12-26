# --strict | functions: equal only as the same cell inside a container
let f = x: x; g = f; s = { h = f; }; in [ (f == f) ([ f ] == [ f ]) ([ g ] == [ f ]) ({ a = f; } == { a = f; }) ([ s.h ] == [ s.h ]) (s == s) ([ s ] == [ s ]) ([ map ] == [ map ]) ([ builtins.map ] == [ builtins.map ]) (map == map) ]
