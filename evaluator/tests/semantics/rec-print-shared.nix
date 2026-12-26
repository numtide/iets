# --strict | a set that occurs two times is not a cycle
let s = { x = 1; }; in { a = s; b = s; c = [ s s ]; }
