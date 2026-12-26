# --strict | builtins.hasAttr 1 (throw): the type error of the name wins, so tryEval does not catch
builtins.tryEval (builtins.hasAttr 1 (throw "set"))
