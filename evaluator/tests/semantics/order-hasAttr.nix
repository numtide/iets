# --strict | builtins.hasAttr: name first, then the set
let t = builtins.trace; in builtins.hasAttr (t "name" "x") (t "set" { x = 1; })
