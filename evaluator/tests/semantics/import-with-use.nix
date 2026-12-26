# --strict | an unknown name under 'with' fails at use
builtins.tryEval (import ./ok-with.data).b
