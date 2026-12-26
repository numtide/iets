# --strict | after a caught throw inside a cycle-free value the outer value stays usable
let x = { a = if (builtins.tryEval y).success then 1 else 2; }; y = throw "y"; in [ x.a (builtins.tryEval y) x.a ]
