# --strict | a strict last argument with its own 'let' and closures, then more use of the same frame
let f = c: let t = x: c + x; in builtins.length (let a = c; l = [ (x: a) (y: t y) ]; in l) + (let d = c * 2; e = x: d + t x; in e 1) + builtins.length (map (x: x + c) (let u = c; in [ u (t u) ])); in [ (f 1) (f 10) ]
