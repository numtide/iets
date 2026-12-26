# --strict | builtins.getAttr: name first, then the set
let t = builtins.trace; in builtins.getAttr (t "name" "x") (t "set" { x = t "value" 1; })
