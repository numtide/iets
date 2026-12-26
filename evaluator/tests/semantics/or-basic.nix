# --strict | or: missing at any level, null value, non-set in the path
let s = { a.b = 1; n = null; i = 5; }; in [ (s.a.b or 0) (s.a.c or 0) (s.z.y.x or 0) (s.n or 0) (s.i.q or 0) (s.a.c or (s.a.b or 0)) (s.n.x or 1) ("str".x or 2) ]
