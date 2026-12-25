# --strict --json | the same derivations again after collections
# often
let
  long = k: builtins.concatStringsSep "," (builtins.genList (i: toString (i * k)) 400);
  drv = k: derivation { name = "d${toString (builtins.bitAnd k 3)}"; system = "s"; builder = "/b"; script = long k; dep = if k > 4 then drv (k - 4) else null; tail = builtins.substring 100 300 (long k); };
  paths = r: map (k: [ (drv k).drvPath (drv k).outPath ]) (builtins.genList (k: k + r) 24);
in [ (paths 0) (paths 3) (paths 0 == paths 0) (paths 1 == paths 2) (builtins.elem (drv 5) [ (drv 4) (drv 5) ]) (map (k: drv k == drv k) [ 1 2 3 9 ]) ]
