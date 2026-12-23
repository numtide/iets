# --strict | print of repeated values: a set by its object, a list by its cell
let l = [ 1 ]; s = { x = 1; }; id = x: x; e = { }; in { a = l; b = l; c = id l; d = s; e = id s; f = s // { }; g = removeAttrs s [ ]; h = { } // s; i = e; j = e; k = map id [ s ]; m = builtins.filter (x: true) l; n = l ++ [ ]; }
