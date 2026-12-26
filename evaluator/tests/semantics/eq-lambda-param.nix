# --strict | a parameter is the cell of the caller; a wrapped value is a new cell
let f = x: x; id = x: x; in [ ((x: [ x ] == [ f ]) f) ((x: [ x ] == [ x ]) (id f)) ([ (id f) ] == [ f ]) (let l = [ f ]; in l == [ (builtins.head l) ]) (let l = [ f ]; in l == map id l) (let l = [ f ]; in builtins.filter (x: true) l == l) (let l = [ f ]; in l ++ [ ] == l) ]
