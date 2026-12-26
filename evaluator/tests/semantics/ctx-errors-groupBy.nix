# --strict | groupBy with a name with context fails
builtins.groupBy (x: builtins.appendContext "x" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }) [ 1 ]
