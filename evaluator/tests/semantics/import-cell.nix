# --strict | two imports of the same file give the same members
let f = import ./pos-lib.data; g = import ./pos-lib.data; in [ (f == g) ([ f.f ] == [ g.f ]) ([ f ] == [ g ]) ]
