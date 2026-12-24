# --strict | == of sets with functions: a function is equal only to itself in the same cell
let
  # Nix makes these names here, and this evaluator leaves a long value out until somebody needs it.
  unused = { b-name = 1; a-name = 2; c-name = "a text that makes this value long enough to be left out by a parser that reads only what it needs"; };
  id = x: x;
  f = x: x;
  s = { a-name = f; b-name = y: y; c-name = id 1; };
in
[
  (s == s)
  (s == s // { c-name = id 1; })
  (s == s // { c-name = id 2; })
  (s == s // { b-name = y: y; })
  (s == s // { a-name = f; })
  (s == { inherit (s) a-name b-name c-name; })
  ({ a-name = f; b-name = id 1; } == { a-name = f; b-name = id 1; })
  ({ a-name = f; b-name = id 1; } == { b-name = id 1; a-name = f; })
  ({ a-name = x: x; b-name = id 1; } == { a-name = x: x; b-name = id 1; })
  ([ f ] == [ f ])
]
