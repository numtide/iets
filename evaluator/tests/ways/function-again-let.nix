# --strict --show-trace | the trace needs the function of a call that failed again, and a `let` in front of it makes much garbage
# fails
let
  work = n: builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) n);
  walk = n: if n == 0 then 0 else builtins.head [ (work 3) ] + walk (n - 1);
  f = x: (let v = walk x; in (y: builtins.seq (walk y + v) (z: true)) x) 1 2;
in
f 1000
