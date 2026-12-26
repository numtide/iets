# --strict | outputHash = null
(derivation { name = "f"; system = "x"; builder = "b"; outputHash = null; outputHashAlgo = "sha256"; }).outPath
