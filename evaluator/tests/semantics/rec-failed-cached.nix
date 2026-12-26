# --strict | a thunk that threw keeps the error: the trace prints once
let x = builtins.trace "once" (throw "e"); in [ (builtins.tryEval x) (builtins.tryEval x) ]
