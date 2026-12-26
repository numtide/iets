# --strict | a string with context as argument of getAttr fails
builtins.getAttr (builtins.appendContext "x" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }) { x = 1; }
