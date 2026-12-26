# --strict | or inside a list and as a name
let or = 1; f = x: y: x; s = { a = 2; }; in [ s.a or 3 s.b or 4 ]
