# --strict | a // b: the type of b is checked before a is evaluated (type error is not caught)
builtins.tryEval ((throw "left") // 1)
