# --strict | == of sets stops at the first different pair in the order of the names, before a value that fails
let
  # Nix makes these names here, and this evaluator leaves a long value out until somebody needs it.
  unused = { b-name = 1; a-name = 2; c-name = "a text that makes this value long enough to be left out by a parser that reads only what it needs"; };
  id = x: x;
  make = n: m: { a-name = throw "a"; b-name = id n; c-name = if m then throw "c" else id 1; };
in
[
  (make 1 true == make 2 true)
  (builtins.tryEval (make 1 true == make 1 true))
  (make 1 false == make 1 true)
]
