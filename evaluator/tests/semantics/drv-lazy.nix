# --strict | derivation: name and type are readable although an attribute throws
let d = derivation { name = "d"; system = "x"; builder = "b"; bad = throw "bad"; }; in [ d.name d.type (builtins.tryEval d.drvPath) d.outputName ]
