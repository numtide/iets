# --strict | a call of a builtin counts too: 4,990 levels of f + elemAt work
let l = builtins.genList (i: if i == 0 then 0 else builtins.elemAt l (i - 1) + 1) 5000; in builtins.elemAt l 4990
