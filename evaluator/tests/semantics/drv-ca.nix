# --strict | __contentAddressed needs an experimental feature
(derivation { name = "d"; system = "x"; builder = "b"; __contentAddressed = true; }).drvPath
