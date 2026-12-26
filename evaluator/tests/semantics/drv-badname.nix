# --strict | a name with a bad character
(derivation { name = "a b"; system = "x"; builder = "b"; }).drvPath
