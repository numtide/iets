# --strict | functionArgs of a curried function after one argument
let f = x: { a, b ? 1, ... }: a; in [ (builtins.functionArgs (f 1)) (builtins.functionArgs f) (builtins.functionArgs builtins.add) ]
