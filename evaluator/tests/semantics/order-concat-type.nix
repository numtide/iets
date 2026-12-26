# --strict | a ++ b: both are evaluated before the type checks
builtins.tryEval (1 ++ (throw "right"))
