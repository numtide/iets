#  | print without --strict shows which values are thunks
let y = 1 + 1; z = builtins.seq y y; in { a = [ 1 ]; b = { c = 1; }; f = x: x; g = y; h = 1; i = "s"; j = 1 + 1; k = [ ]; l = { }; m = y; n = -1; o = null; p = true; q = map; r = builtins.map; s = ./x; t = 1.5; u = "a${"b"}"; v = z; }
