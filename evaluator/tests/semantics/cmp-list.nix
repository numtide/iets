# --strict | lists compare item by item; equal items are skipped with ==
let f = x: x; in [ ([ 1 2 ] < [ 1 3 ]) ([ ] < [ 1 ]) ([ 1 ] < [ ]) ([ f 1 ] < [ f 2 ]) ([ "a" ] < [ "b" ]) ([ 1.5 ] < [ 2 ]) ([ [ 1 ] ] < [ [ 2 ] ]) ([ null 1 ] < [ null 2 ]) ]
