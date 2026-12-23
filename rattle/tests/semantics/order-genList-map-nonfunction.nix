# --strict | map with a non-function and an unused result fails at the call
builtins.length (map 1 [ 1 2 ])
