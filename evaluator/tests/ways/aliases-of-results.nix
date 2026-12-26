# --json --strict | a cell of one result is no other name of a cell that an earlier result had in the same place
# often
# again order
let
  f = x: x;
  id = y: y;
  # `b` and `c` are other names of `a`. Nobody asks here.
  names = i: let a = id f; b = a; c = a; in builtins.seq b (builtins.seq c i);
  # The same places, with cells of their own.
  cells = i: let a = id f; b = id f; c = id f; in builtins.seq b (builtins.seq c [ i ([ b ] == [ c ]) ]);
  many = n: builtins.genList (i: if i - i / n * n == 0 then cells i else names i) 80;
in many 2 ++ many 3 ++ many 7 ++ builtins.genList (i: if i / 5 / 2 * 2 == i / 5 then names i else cells i) 80
