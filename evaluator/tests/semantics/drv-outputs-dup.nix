# --strict | duplicate output
(derivation { name = "o"; system = "x"; builder = "b"; outputs = [ "out" "out" ]; }).drvPath
