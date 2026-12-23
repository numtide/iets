# --strict | listToAttrs: first duplicate wins, values are lazy
let r = builtins.listToAttrs [ { name = "a"; value = 1; } { name = "a"; value = throw "no"; } { name = "b"; value = throw "lazy"; extra = 1; } ]; in [ r.a (builtins.attrNames r) ]
