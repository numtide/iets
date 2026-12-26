# --strict | a name that ends in .drv
(derivation { name = "a.drv"; system = "x"; builder = "b"; }).drvPath
