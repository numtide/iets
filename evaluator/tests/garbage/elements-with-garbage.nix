# each element of the result makes much garbage, and the code for the next one starts just before the collection
# memory 900 OPEN: what is garbage before the code of an element starts, stays until that code ends. Nix frees it.
let
  inherit (builtins) elem foldl' genList;
  work = i: foldl' (a: b: a + b - a / 3) i (genList (x: x * i) 20000);
  search = d: elem { x = work d; y = work (d + 1); } (genList (i: { x = work i; y = [ (work i) ]; }) 1000);
in map search [ 1 2 3 ]
