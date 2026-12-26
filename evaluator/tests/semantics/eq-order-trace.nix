# --strict | == of sets stops at the first different pair in the order of the names, before a value with a trace
let
  # Nix makes these names here, and this evaluator leaves a long value out until somebody needs it.
  unused = { b-name = 1; a-name = 2; c-name = "a text that makes this value long enough to be left out by a parser that reads only what it needs"; };
  id = x: x;
  make = n: { a-name = builtins.trace "a ${n}" 1; b-name = id n; c-name = builtins.trace "c ${n}" 1; };
in
[
  (make "x" == make "y")
  (make "same" == make "same")
]
