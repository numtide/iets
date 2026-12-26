# --strict | merge of nested definitions
let n = "d"; in { a.b = 1; a.c.d = 2; a = { e = 3; c = { f = 4; }; }; b = rec { x = 1; y = x; }; b.z = 5; ${n}.q = 6; }
