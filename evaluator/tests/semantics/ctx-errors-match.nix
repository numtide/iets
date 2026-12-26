# --strict | a pattern with context fails, a subject is accepted
builtins.match (builtins.appendContext "x" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }) "x"
