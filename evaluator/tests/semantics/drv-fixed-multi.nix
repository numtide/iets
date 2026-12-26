# --strict | outputHash with two outputs is an error
(derivation { name = "f"; system = "x"; builder = "b"; outputs = [ "out" "dev" ]; outputHash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; }).outPath
