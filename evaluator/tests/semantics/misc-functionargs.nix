# --strict | functionArgs
[ (builtins.functionArgs ({ a, b ? throw "x", ... }: 1)) (builtins.functionArgs (x: 1)) (builtins.functionArgs ({ }: 1)) (builtins.functionArgs map) ]
