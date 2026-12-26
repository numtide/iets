# --json --strict | item a walks a chain of 60,000 values, and the last item needs only its end
let
  n = 60000;
  pad = k: builtins.genList (i: { x = i; y = i + k; }) 300000;
  xs = builtins.genList (i: if i == 0 then { v = 0; l = [ ]; } else let p = builtins.elemAt xs (i - 1); in { v = p.v + 1; l = [ i ]; }) n;
  walk = builtins.foldl' (a: x: a + x.v) 0 xs;
  burn = k: builtins.length (builtins.filter (e: e.y > 5) (pad k));
in {
  a = walk + burn 1;
  b = burn 2;
  c = burn 3;
  d = burn 4;
  e = burn 5;
  z = (builtins.elemAt xs (n - 1)).v;
}
