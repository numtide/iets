# --strict | a dynamic name equal to a static one fails
let n = "a"; in { a = 1; ${n} = 2; }
