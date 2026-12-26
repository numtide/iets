# --strict | == with 'type' in the left set only does not force it when the counts differ... it does
builtins.tryEval ({ type = throw "t"; a = 1; } == { b = 1; })
