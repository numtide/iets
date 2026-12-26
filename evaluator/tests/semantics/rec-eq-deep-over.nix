# --strict | == of lists nested 10,100 deep fails
let m = n: builtins.foldl' (a: _: [ a ]) [ ] (builtins.genList (x: x) n); in m 10100 == m 10100
