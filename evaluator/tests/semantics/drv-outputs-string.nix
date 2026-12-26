# --strict | derivationStrict with outputs as a string
builtins.attrNames (derivationStrict { name = "o"; system = "x"; builder = "b"; outputs = " dev  out "; })
