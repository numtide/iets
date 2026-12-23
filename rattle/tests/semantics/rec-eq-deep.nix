# --strict | == of lists nested 9,000 deep
let m = n: builtins.foldl' (a: _: [ a ]) [ ] (builtins.genList (x: x) n); in m 9000 == m 9000
