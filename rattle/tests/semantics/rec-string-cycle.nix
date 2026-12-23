# --strict | a cycle through a string and a set of a fixed point
let s = rec { a = "${b}"; b = "x${c}"; c = a; }; in s.a
