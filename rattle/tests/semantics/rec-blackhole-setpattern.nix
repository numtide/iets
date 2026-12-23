# --strict | a fixed point through a strict set pattern
let f = { a, b ? a }: { a = 1; c = b; }; r = f r; in r.c
