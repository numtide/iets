# --strict | __structuredAttrs: JSON types are kept, args and __ignoreNulls are not in it
(derivation { name = "d"; system = "x"; builder = "b"; __structuredAttrs = true; t = true; i = 1; fl = 1.5; n = null; l = [ 1 [ ] { a = 1; } ]; o = { outPath = "/x"; z = 1; }; args = [ "a" 1 ]; outputs = [ "out" "dev" ]; "é\n" = "\t"; }).drvPath
