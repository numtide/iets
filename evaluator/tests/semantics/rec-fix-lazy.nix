# --strict | a fixed point through a lazy argument works
let fix = f: let x = f x; in x; r = fix (self: { a = 1; b = self.a + 1; }); ext = fix (self: r // { a = 10; c = self.a; }); in [ r ext ]
