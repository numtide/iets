# --strict | infinite recursion through a thunk
let a = b; b = a; in a
