# --strict | fixed output with structured attributes
let d = derivation { name = "f"; system = "x"; builder = "b"; __structuredAttrs = true; outputHash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; outputHashMode = "recursive"; }; in [ d.drvPath d.outPath ]
