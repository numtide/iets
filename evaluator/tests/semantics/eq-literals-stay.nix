# | == evaluates literals only up to the first pair that differs, in the order of the names, also for literals inside of others
let
  zz = 1; m = 1; aa = 1; k = 1;
  pair = left: right: { inherit left right; equal = left == right; };
  open = x: x;
  tests = [
    (pair { zz = [ 1 ]; m = 1; aa = { k = [ 2 ]; }; } { zz = [ 1 ]; m = 2; aa = { k = [ 2 ]; }; })
    (pair { zz = [ 1 ]; m = 1; aa = { k = [ 2 ]; }; } { zz = [ 1 ]; m = 1; aa = { k = [ 2 ]; }; })
    (pair { zz = [ 1 [ 3 ] ]; aa = { k = [ 2 ]; }; } { zz = [ 1 [ 4 ] ]; aa = { k = [ 2 ]; }; })
    (pair { zz = { k = [ 1 ]; m = [ 2 ]; }; aa = [ [ ] ]; } { zz = { k = [ 1 ]; m = [ 3 ]; }; aa = [ [ ] ]; })
    (pair { zz = [ 1 ]; m = open 1; aa = [ 2 ]; } { zz = [ 1 ]; m = open 2; aa = [ 2 ]; })
    (pair { zz = [ 1 ]; m = open 1; aa = [ 2 ]; } { zz = [ 1 ]; m = open 1; aa = [ 2 ]; })
    (pair { zz = [ 1 ]; m = [ 1 ]; } { zz = [ 1 ]; aa = [ 1 ]; })
    (pair { zz = [ 1 ]; m = x: x; } { zz = [ 1 ]; m = x: x; })
    (pair [ { zz = [ 1 ]; m = [ 2 ]; } [ 3 ] ] [ { zz = [ 1 ]; m = [ 2 ]; } [ 4 ] ])
    (pair { type = [ 1 ]; zz = [ 1 ]; } { type = [ 1 ]; zz = [ 1 ]; })
  ];
in
builtins.deepSeq (map (p: p.equal) tests) tests
