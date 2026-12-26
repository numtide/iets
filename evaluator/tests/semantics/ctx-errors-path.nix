# --strict | path + string with context fails
/a + (builtins.appendContext "/x" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; })
