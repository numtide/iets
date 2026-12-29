# --strict | the same for the argument of a function with a set pattern
# fails
# often
let
  list = [ { } 1 ];
  f = _: { x = [ 1 ]; z = toString (({ a }: a) list); };
in
[ (f 1 == f 0) ]
