# --strict | 1 + throw: b is evaluated
builtins.tryEval (1 + (throw "right"))
