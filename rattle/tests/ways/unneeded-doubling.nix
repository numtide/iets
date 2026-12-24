# --json --strict | a helper makes strings that double and that nobody needs, while the main thread has much work before the error
# memory threads 1100
# memory race 2000
# memory pauses 2000
# slow
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  start = toString (work 1);
  double = builtins.foldl' (a: b: a + a) start (builtins.genList (x: x) 27);
  long = builtins.genList (i: builtins.stringLength (double + toString i)) 40;
in
[ warm (builtins.tryEval (builtins.deepSeq [ (builtins.seq (work (builtins.foldl' (a: i: a + work i) 0 (builtins.genList (x: x) 6000))) (throw "x")) long ] 1)) ]
