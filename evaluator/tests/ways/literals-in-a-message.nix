# --strict | the message of a failed operation evaluates literals of a comparison that runs, above the records of the calls
# fails
# often
let
  list = [ { } 1 ];
  # Nix has compared `x` before it comes to `z`, and the message shows the list without the value of `{ }`.
  f = _: { x = [ 1 ]; z = toString list.name; };
in
[ (f 1 == f 0) ]
