# --strict | dynamic names: source order; the set is not usable before all names are known
let t = builtins.trace; in { ${t "1" "z"} = 1; ${t "2" "y"} = 2; "${t "3" "x"}" = 3; }.y
