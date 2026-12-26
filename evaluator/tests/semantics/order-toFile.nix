# --strict | toFile, hashFile, path builtins: name first
builtins.tryEval (builtins.toFile 1 (throw "text"))
