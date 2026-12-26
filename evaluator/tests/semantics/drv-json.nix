# --strict | __json as an attribute
[ (derivation { name = "d"; system = "x"; builder = "b"; __json = "{\"b\": 1,   \"a\":[1.0,2]}"; other = "x"; }).drvPath ]
