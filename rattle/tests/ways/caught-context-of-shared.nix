# --json --strict | the text of a context is a trace, and the error comes from a value that another thread may have evaluated
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 300);
  shared = builtins.genList (i: { v = builtins.seq (work i) (throw "x"); }) 40;
  item = i: {
    first = (builtins.tryEval (builtins.addErrorContext (builtins.trace "context ${toString i}" "c") (builtins.elemAt shared i).v)).success;
    again = (builtins.tryEval (builtins.elemAt shared (39 - i)).v).success;
  };
in
builtins.genList item 40
