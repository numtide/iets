# --strict | attributes are evaluated in name order, name first
let t = builtins.trace; in (derivationStrict { b = t "b" 1; a = t "a" 1; name = t "name" "d"; system = t "system" "x"; builder = t "builder" "b"; Z = t "Z" 1; args = t "args" [ ]; __ignoreNulls = t "ignore" false; __structuredAttrs = t "structured" false; }).drvPath
