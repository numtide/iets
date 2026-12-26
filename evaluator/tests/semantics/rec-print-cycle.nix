# --strict | print of a cyclic set
let s = { a = s; l = [ s ]; }; in s
