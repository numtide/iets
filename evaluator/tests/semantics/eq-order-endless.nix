# --strict | == of sets stops at the first different pair in the order of the names, before a value that never ends
let
  # Nix makes these names here, and this evaluator leaves a long value out until somebody needs it.
  unused = { b-name = 1; a-name = 2; c-name = "a text that makes this value long enough to be left out by a parser that reads only what it needs"; };
  id = x: x;
  endless = n: builtins.genericClosure { startSet = [ { key = n; } ]; operator = x: [ { key = x.key + 1; } ]; };
  make = n: { a-name = endless 0; b-name = id n; c-name = endless 1; };
in
[
  (make 1 == make 2)
  (make 1 != make 2)
  (builtins.elem (make 1) [ (make 2) (make 3) ])
  ({ x = make 1; } == { x = make 2; })
  ([ (make 1) ] == [ (make 2) ])
]
