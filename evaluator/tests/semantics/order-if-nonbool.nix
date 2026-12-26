# --strict | if with a value that is not Boolean
builtins.tryEval (if 1 then throw "a" else throw "b")
