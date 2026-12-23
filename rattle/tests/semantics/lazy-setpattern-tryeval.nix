# --strict | a missing argument is not caught by tryEval
builtins.tryEval (({ a }: a) { })
