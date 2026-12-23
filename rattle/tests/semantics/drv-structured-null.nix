# --strict | __structuredAttrs with __ignoreNulls
let d = x: (derivation ({ name = "d"; system = "x"; builder = "b"; __structuredAttrs = true; } // x)).drvPath; in [ (d { __ignoreNulls = true; n = null; m.x = null; }) (d { n = null; }) (d { }) (d { __structuredAttrs = false; }) ]
