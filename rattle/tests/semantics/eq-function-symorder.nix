# --strict | the order of let cells is the symbol order, and 'type' has a low number: [foo]==[type] is true, [foo2]==[later] is false
let foo = type; type = x: x; foo2 = laterName; laterName = x: x; in [ ([ foo ] == [ type ]) ([ foo2 ] == [ laterName ]) ]
