# --strict | two derivations compare by outPath only
[ ({ type = "derivation"; outPath = "a"; x = 1; } == { type = "derivation"; outPath = "a"; y = throw "no"; }) ({ type = "derivation"; x = 1; } == { type = "derivation"; x = 1; }) ]
