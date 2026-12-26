# --strict | __ignoreNulls removes null attributes; it is not in the environment
let d = x: (derivation ({ name = "d"; system = "x"; builder = "b"; } // x)).drvPath; in [ (d { __ignoreNulls = true; n = null; } == d { }) (d { __ignoreNulls = false; n = null; } == d { n = ""; }) (d { __ignoreNulls = false; } == d { }) (d { __ignoreNulls = true; }) ]
