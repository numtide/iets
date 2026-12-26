# --strict | outputs: as a string, order, own output in an attribute
let d = x: let r = derivation ({ name = "o"; system = "x"; builder = "b"; } // x); in [ r.drvPath r.outPath ]; in [ (d { outputs = [ "dev" "out" ]; }) (d { outputs = [ "out" "dev" ]; }) (d { outputs = [ "bin" ]; }) (d { outputs = [ "out" ]; out = "x"; }) (d { out = "x"; }) ]
