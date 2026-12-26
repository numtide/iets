# --strict | toJSON follows outPath and __toString with any value under outPath
map builtins.toJSON [ { outPath = 5; } { outPath.foo = true; } { outPath = [ 1 { outPath = "x"; } ]; b = 2; } { __toString = _: "s"; outPath = 1; } { a = null; b = 1.0; "c\"" = [ ]; } ]
