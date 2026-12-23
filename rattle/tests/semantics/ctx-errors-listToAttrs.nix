# --strict | a name with context in listToAttrs fails
builtins.listToAttrs [ { name = builtins.appendContext "x" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }; value = 1; } ]
