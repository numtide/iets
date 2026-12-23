# --strict | functionArgs of a functor is an error
builtins.functionArgs { __functor = _: { a }: a; }
