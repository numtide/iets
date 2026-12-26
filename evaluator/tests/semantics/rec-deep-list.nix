#  | toJSON of a list nested 9,000 deep
builtins.stringLength (builtins.toJSON (builtins.foldl' (a: _: [ a ]) [ ] (builtins.genList (x: x) 9000)))
