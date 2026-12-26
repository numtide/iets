# --strict --json | the same derivations again after collections, some with attributes that are still there
# often
let
  g = k: builtins.length (builtins.genList (x: { a = x; }) (300 + k));
  long = k: builtins.concatStringsSep "," (builtins.genList (i: toString (i * k)) 400);
  drv = k: builtins.seq (g k) (derivation {
    name = "d${toString k}"; system = "s"; builder = "/b"; script = long k; tail = builtins.substring 100 300 (long k);
    dep = if k > 4 then drv (k - 4) else null;
  });
  kept = map drv (builtins.genList (k: k) 16);
  paths = list: map (d: [ d.drvPath d.outPath ]) list;
  # Each second one dies, and the others move to its place.
  small = k: builtins.seq (g k) (derivation { name = "s${toString k}"; system = "s"; builder = "/b"; number = k; });
  half = k: let d = small k; in builtins.seq d.drvPath (if k / 2 * 2 == k then d else k);
  halves = map half (builtins.genList (k: k) 40);
  some = r: paths (map (k: small (k * 2 + r)) (builtins.genList (k: k) 20));
  again = r: paths (map drv (builtins.genList (k: k + r) 16));
in [
  (paths kept) (again 0 == paths kept) (again 3) (again 1 == again 2) (again 3 == again 3) (builtins.elem (drv 5) [ (drv 4) (drv 5) ])
  (map (d: builtins.stringLength d.script + g 1) kept) (paths kept == again 0)
  (builtins.deepSeq (map builtins.isAttrs halves) (g 1)) (some 1) (some 0) (map (d: if builtins.isAttrs d then d.number else 0) halves)
]
