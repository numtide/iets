# --json --strict | a function in two lists is still one function after its values were forgotten
let
  pad = k: builtins.genList (i: { x = i; y = i + k; }) 300000;
  burn = k: builtins.length (builtins.filter (e: e.y > 5) (pad k));
  mk = k: let f = x: x + k; in { a = [ f ]; b = [ f ]; };
  t = mk 1;
  left = t.a;
  right = t.b;
  use = v: builtins.length v;
in {
  a = use left + use right + burn 1;
  b = use left + burn 2;
  c = use left + burn 3;
  d = use left + burn 4;
  e = use left + burn 5;
  f = left == right;
  g = burn 6;
  h = use right + burn 7;
  z = left == right;
}
