# --json --strict | functions of two equal calls differ, and a function is equal to itself in a list
let
  f = import ./files/function.nix;
  p = f { a = 1; };
  q = f { a = 1; };
in
{ two = p.g == q.g; one = p.g == p.g; same = [ p.g ] == [ p.g ]; }
