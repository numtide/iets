# --strict | removeAttrs with unknown and repeated names; intersectAttrs both directions
let s = { a = 1; b = 2; c = 3; }; in [ (removeAttrs s [ "a" "zz" "a" ]) (builtins.intersectAttrs { a = 0; z = 0; } s) (builtins.intersectAttrs s { a = 0; }) ]
