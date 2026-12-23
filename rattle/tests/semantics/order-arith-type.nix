# --strict | a - b: both are evaluated before the type checks
[ (builtins.tryEval ("x" - (throw "right"))) (builtins.tryEval ("x" * (throw "right"))) (builtins.tryEval ("x" / (throw "right"))) (builtins.tryEval ("x" < (throw "right"))) ]
