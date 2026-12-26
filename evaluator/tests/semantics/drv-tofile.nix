# --strict | toFile with references
let a = builtins.toFile "a" "x"; in [ a (builtins.toFile "b" "see ${a}") (builtins.getContext (builtins.toFile "b" "see ${a}")) ]
