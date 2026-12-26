# --strict | with a set that depends on the body
let s = with s; { a = 1; b = a; }; in s.b
