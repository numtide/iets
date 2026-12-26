# lists without an end from sets of head and tail
# memory 218
let
  numbers = n: { head = n; tail = numbers (n + 1); };
  keep = f: s: if f s.head then { inherit (s) head; tail = keep f s.tail; } else keep f s.tail;
  at = n: s: if n == 0 then s.head else at (n - 1) s.tail;
  round = sum: i: sum + at 2000 (keep (x: x / 3 * 3 == x) (numbers i));
in
builtins.foldl' round 0 (builtins.genList (i: i) 300)
