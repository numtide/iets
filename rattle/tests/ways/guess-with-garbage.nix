# --json --strict | Nix ends a comparison before a value without an end that makes only garbage. Several threads do not know that
# again order
let
  # Nix makes these names here, and this evaluator leaves a long value out until somebody needs it.
  unused = { b-name = 1; a-name = 2; c-name = "a text that makes this value long enough to be left out by a parser that reads only what it needs"; };
  inherit (builtins) deepSeq foldl' genList length toString;
  id = x: x;
  work = i: foldl' (a: b: a + b) i (genList (x: x) 2000);
  many = genList (x: x) 1000000;
  endless = n: foldl' (a: i: foldl' (b: j: length [ a b i j ]) a many) n many;
  make = n: { a-name = endless 0; b-name = id n; c-name = endless 1; };
  living = genList (i: { name = toString i; value = [ (work i) ]; }) 400;
in
[ (deepSeq living 1) (make 1 == make 2) (make 1 != make 2) (builtins.elem (make 1) [ (make 2) (make 3) ]) ([ (make 1) ] == [ (make 2) ]) living ]
