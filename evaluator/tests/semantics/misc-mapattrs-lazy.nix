# --strict | mapAttrs: function not forced, one cell for each entry
let r = builtins.mapAttrs (n: v: builtins.trace "call-${n}" v) { a = 1; b = 2; }; in [ r.a r.a (r // { c = 3; }).a (builtins.attrNames (builtins.mapAttrs (throw "f") { x = 1; })) ]
