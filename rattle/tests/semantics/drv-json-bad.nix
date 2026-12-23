# --strict | __json that is not JSON
(derivation { name = "d"; system = "x"; builder = "b"; __json = "{"; }).drvPath
