# --strict | a dynamic name with context fails
{ ${builtins.appendContext "x" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }} = 2; }
