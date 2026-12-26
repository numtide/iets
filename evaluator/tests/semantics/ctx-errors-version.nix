# --strict | compareVersions with context fails
builtins.compareVersions (builtins.appendContext "1" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }) "1"
