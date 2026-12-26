# --strict | genList with count 0 still forces the function
builtins.tryEval (builtins.genList (throw "f") 0)
