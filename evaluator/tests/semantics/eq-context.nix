# --strict | context does not take part in ==
let p = builtins.placeholder "out"; s = builtins.appendContext "x" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }; in [ (s == "x") (builtins.elem s [ "x" ]) ({ x = 1; }.${builtins.unsafeDiscardStringContext s}) ]
