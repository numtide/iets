# --strict | addErrorContext does not force its text without an error
[ (builtins.addErrorContext (throw "ctx") 1) (builtins.tryEval (builtins.addErrorContext "c" (throw "x"))) ]
