# --strict | == of two sets with a 'type' forces both types, also if the names differ
builtins.tryEval ({ type = throw "t"; a = 1; } == { type = 1; b = 1; c = 1; })
