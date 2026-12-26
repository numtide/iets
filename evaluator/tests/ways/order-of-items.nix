# --json --strict | groupBy, partition, == and filter over values that several threads make
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 5000);
  item = i: { v = work i; name = "n${toString (i / 3)}"; t = builtins.tryEval (if i / 7 * 7 == i then throw "seven" else work i); f = x: x + i; };
  all = builtins.genList item 600;
  g = builtins.groupBy (x: x.name) all;
  p = builtins.partition (x: x.t.success) all;
in {
  g = builtins.mapAttrs (n: map (x: x.v)) g; r = map (x: x.v) p.right; w = map (x: x.v) p.wrong;
  e = builtins.elemAt all 5 == builtins.elemAt all 5; e2 = [ (builtins.head all) ] == [ (builtins.head all) ];
  e3 = (builtins.head all).f == (builtins.head all).f; e4 = builtins.filter (x: x == builtins.elemAt all 9) all != [ ];
  pos = builtins.unsafeGetAttrPos "v" (builtins.head all);
}
