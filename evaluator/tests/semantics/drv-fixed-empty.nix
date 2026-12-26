# --strict | outputHash = "" gives a warning and a zero hash
let d = derivation { name = "f"; system = "x"; builder = "b"; outputHash = ""; outputHashAlgo = "sha256"; }; in [ d.drvPath d.outPath ]
