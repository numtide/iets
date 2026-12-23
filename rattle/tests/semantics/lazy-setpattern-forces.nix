# --strict | a set pattern forces its argument also when no name is used
builtins.tryEval (({ ... }: 1) (throw "arg"))
