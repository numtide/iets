# RW --strict | import of a file that this evaluation put into the store, and of a file below a copied directory
[ (import (builtins.toFile "x.nix" "1 + 1")) (builtins.readFile "${./tree}/a/z") (builtins.attrNames (builtins.readDir "${./tree}")) (builtins.attrNames (builtins.getContext (builtins.readFile "${./tree}/a/z"))) ]
