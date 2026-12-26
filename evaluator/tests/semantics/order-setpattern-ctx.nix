# --strict | the default of a missing argument is evaluated at use, in the scope of all arguments
let t = builtins.trace; in ({ a ? t "a" b, b ? t "b" 1, c ? throw "c" }@args: [ a b a args ]) { }
