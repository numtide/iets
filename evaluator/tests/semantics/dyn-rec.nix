# --strict | dynamic names in rec are not in scope, but see the scope
let k = "dyn"; in rec { a = 1; ${k} = a; b = { inherit a; ${k + "2"} = a; }; }
