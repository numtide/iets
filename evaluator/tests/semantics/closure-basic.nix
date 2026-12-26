# --strict | genericClosure: order, equal keys of different number types, operator order
let t = builtins.trace; in [
  (builtins.genericClosure { startSet = [ { key = 1; } { key = 2; } ]; operator = x: t "op${toString x.key}" (if x.key < 5 then [ { key = x.key * 2; } { key = x.key + 1; } ] else [ ]); })
  (builtins.genericClosure { startSet = [ { key = 1; } { key = 1.0; } { key = 1; a = 2; } ]; operator = x: [ ]; }) (builtins.genericClosure { startSet = [ ]; operator = throw "no"; })
  (builtins.genericClosure { startSet = [ { key = [ 1 "a" ]; } ]; operator = x: [ { key = [ 1 "a" ]; b = 1; } { key = [ 1 "b" ]; } ]; })
]
