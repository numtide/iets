# --strict | seq evaluates the first argument before the second
builtins.tryEval (builtins.seq (1 + { }) (throw "second"))
