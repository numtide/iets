# --strict --json | a derivation that is its own output path
let own = { outPath = own; }; in [ 1 (builtins.tryEval own) own ]
