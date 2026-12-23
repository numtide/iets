# --strict | zipAttrsWith: values in list order, function is lazy
let r = builtins.zipAttrsWith (n: v: if n == "c" then throw "lazy" else { inherit n v; }) [ { a = 1; b = 2; } { b = 3; c = 4; } { a = 5; } ]; in [ r.a r.b (builtins.attrNames r) ]
