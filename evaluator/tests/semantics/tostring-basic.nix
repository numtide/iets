# --strict | __toString before outPath; nested results are coerced again
let a = { __toString = s: "T${s.x}"; x = "1"; outPath = "O"; }; in [ "${a}" (toString a) (toString { outPath = { outPath = "deep"; }; }) (toString { __toString = _: { outPath = "x"; }; }) (toString { __toString = _: 5; }) (a + "z") (builtins.toJSON a) (toString { outPath = 7; }) ]
