# --strict | ceil and floor give integers; out of range is an error
[ (builtins.ceil 1.5) (builtins.floor (-1.5)) (builtins.ceil 3) (builtins.floor 1.0e18) (builtins.typeOf (builtins.floor 2.0)) ]
