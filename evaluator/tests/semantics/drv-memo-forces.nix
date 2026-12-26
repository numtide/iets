# --strict | the same derivation two times: attributes of both calls are evaluated
let t = builtins.trace; d = n: (derivation { name = "d"; system = "x"; builder = "b"; v = t "v${n}" 1; }).drvPath; in [ (d "1" == d "2") ]
