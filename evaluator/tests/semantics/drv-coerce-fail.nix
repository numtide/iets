# --strict | an attribute that is a function fails and names the attribute
(derivation { name = "d"; system = "x"; builder = "b"; f = x: x; }).drvPath
