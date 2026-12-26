# --strict | a.b.${throw}: the throw of the name wins over a type error of a.b
builtins.tryEval ({ b = 1; }.b.${throw "name"})
