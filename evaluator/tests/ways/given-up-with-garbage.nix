# --json --strict | a helper gives up a value without an end, again and again, while the main thread makes garbage
let
  inherit (builtins) deepSeq elemAt foldl' genericClosure genList length seq toString tryEval;
  forever = n: genericClosure { startSet = [ { key = n; } ]; operator = e: [ { key = e.key + 1; text = "value ${toString e.key}"; } ]; };
  work = i: foldl' (a: b: a + b) i (genList (x: x) 3000);
  living = genList (i: { name = "living ${toString i}"; value = [ i (work i) ]; }) 300;
  dying = n: foldl' (a: i: a + length (genList (k: { a = k; b = "${toString i}"; }) 1000)) 0 (genList (i: i) n);
  round = n: [ (tryEval (deepSeq [ (seq (work n) (throw "x")) (forever n) (work 3) (forever (n + 1)) living ] 1)) (dying 60) (elemAt living (n * 7)) ];
in
[ (map round (genList (n: n) 25)) living (foldl' (a: x: a + elemAt x.value 1) 0 living) ]
