# --strict | toString of a list nested 5,000 deep
builtins.stringLength (toString (builtins.foldl' (a: _: [ a 1 ]) [ ] (builtins.genList (x: x) 5000)))
