# --strict | the second argument needs itself, and the function that gets it has a set pattern
rec { b = ((x: ({ }: b)) b b); }
