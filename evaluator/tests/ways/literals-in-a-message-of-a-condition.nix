# --strict | the same for a condition that is no Boolean
# fails
# often
let
  list = [ { } 1 ];
  f = _: { x = [ 1 ]; z = toString (if list then 1 else 2); };
in
[ (f 1 == f 0) ]
