# --strict | a + b: a Boolean on the left fails before b is evaluated
builtins.tryEval (true + (throw "right"))
