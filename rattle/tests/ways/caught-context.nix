# --json --strict | a caught error keeps the trace in the text of its context
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  caught = i: builtins.tryEval (builtins.addErrorContext (builtins.trace "context ${toString i}" "c") (builtins.seq (work i) (throw "x")));
in
builtins.seq warm (map caught (builtins.genList (i: i) 5))
