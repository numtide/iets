# --strict | genericClosure forces only the key
map (x: x.key) (builtins.genericClosure { startSet = [ { key = "a"; bad = throw "b"; } ]; operator = x: [ ]; })
