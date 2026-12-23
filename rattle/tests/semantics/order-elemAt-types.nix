# --strict | elemAt: type error of the index wins over a throw of the list
builtins.tryEval (builtins.elemAt (throw "list") "x")
