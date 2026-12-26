# --json --strict | each item needs the next one, and the last needs the first: an endless recursion, also between threads
# fails
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  n = 100;
  xs = builtins.genList (i: work i + builtins.elemAt xs (if i == n - 1 then 0 else i + 1)) n;
in
builtins.seq warm (builtins.deepSeq xs 1)
