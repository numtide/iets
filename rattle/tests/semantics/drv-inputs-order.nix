# --strict | many inputs: order in the .drv is by path, order in the modulo text is by hash
let f = n: derivation { name = "i${toString n}"; system = "x"; builder = "b"; outputs = [ "out" "dev" ]; }; r = derivation { name = "d"; system = "x"; builder = (f 0).dev; l = builtins.genList f 12; m = (f 3).dev; src = ./tree/a-b; }; in [ r.drvPath r.outPath ]
