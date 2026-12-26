# --strict --show-trace | the same with the set of a `with`, which holds the function
# fails
let
  work = n: builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) n);
  walk = n: if n == 0 then 0 else builtins.head [ (work 3) ] + walk (n - 1);
  f = x: (with { d = builtins.seq (walk x) (y: true); }; ({ g ? 1 }: d) { }) 1 2;
in
f 1000
