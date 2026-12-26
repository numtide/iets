# --strict | assert is caught by tryEval; the condition error is not
[ (builtins.tryEval (assert false; 1)) (builtins.tryEval (assert 1 == 2; 1)) (builtins.tryEval (assert true; 1)) ]
