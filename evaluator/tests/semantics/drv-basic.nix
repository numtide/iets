# --strict | derivation: attributes of the result and laziness
let d = derivation { name = "d"; system = "x"; builder = "b"; outputs = [ "out" "dev" ]; bad = "ok"; }; in { names = builtins.attrNames d; inherit (d) drvPath outPath outputName type; dev = d.dev.outPath; devOut = d.dev.out.outPath; all = map (x: x.outputName) d.all; eq = d == d.dev; }
