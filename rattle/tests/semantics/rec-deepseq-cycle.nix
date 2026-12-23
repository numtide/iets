# --strict | deepSeq of a cyclic set ends
let s = { a = s; l = [ s ]; }; in builtins.deepSeq s 1
