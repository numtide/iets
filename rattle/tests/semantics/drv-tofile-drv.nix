# --strict | toFile with an output reference fails
builtins.toFile "b" "${derivation { name = "d"; system = "x"; builder = "b"; }}"
