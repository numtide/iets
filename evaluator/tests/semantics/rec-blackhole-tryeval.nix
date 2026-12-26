# --strict | tryEval does not catch infinite recursion
let a = a + 1; in builtins.tryEval a
