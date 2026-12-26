# --strict | __structuredAttrs with allowedReferences gives a warning
(derivation { name = "d"; system = "x"; builder = "b"; __structuredAttrs = true; allowedReferences = [ ]; }).drvPath
