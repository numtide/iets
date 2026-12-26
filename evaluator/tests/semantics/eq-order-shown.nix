# | == of sets evaluates no value after the first different pair
let
  # Nix makes these names here, and this evaluator leaves a long value out until somebody needs it.
  unused = { b-name = 1; a-name = 2; c-name = "a text that makes this value long enough to be left out by a parser that reads only what it needs"; };
  id = x: x;
  function = x: x;
  make = n: {
    a-name = id 1;
    b-name = id n;
    c-name = { x = 1; };
    f = y: y;
    g = function;
    k = "text";
    l = [ 1 ];
    n = 1 + 1;
    s = { inherit id; }.id;
  };
  a = make 1;
  b = make 2;
  c = make 1 // { d = 1; };
  d = removeAttrs c [ "d" ];
  e = { f = x: x; g = function; h = id 1; };
in
builtins.seq (a == b) (builtins.seq (c == d) (builtins.seq (e == e // { h = id 2; }) [ a b d e ]))
