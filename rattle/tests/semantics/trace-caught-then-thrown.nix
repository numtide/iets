# --strict | an error that was caught keeps the traces of its first evaluation when it is thrown again
let s = throw "again"; in [ (builtins.tryEval (builtins.seq 1 s)).success s ]
