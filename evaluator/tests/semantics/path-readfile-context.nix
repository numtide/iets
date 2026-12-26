# RW --strict | readFile of a store file: the references that occur in the text become context
let a = builtins.toFile "a" "x"; b = builtins.toFile "b" "see ${a}"; in [ (builtins.readFile b) (builtins.attrNames (builtins.getContext (builtins.readFile b))) (builtins.pathExists b) ]
