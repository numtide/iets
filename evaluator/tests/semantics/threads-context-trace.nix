# --strict | tryEval evaluates the text of addErrorContext, and that can print
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  item = i: builtins.tryEval (builtins.addErrorContext (builtins.trace "context ${toString i}" "c") (builtins.seq (work i) (throw "x")));
in [ warm (builtins.genList item 5) ]
