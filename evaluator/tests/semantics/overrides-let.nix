# --strict | __overrides has no meaning in let and in plain sets
[ (let __overrides = { a = 2; }; a = 1; in a) { __overrides = { a = 2; }; a = 1; } ]
