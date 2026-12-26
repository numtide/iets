# --strict | builtins.path: filter sees names in byte order
let r = builtins.path { path = ./tree; name = "t"; filter = p: t: builtins.trace "${baseNameOf p} ${t}" true; }; in r
