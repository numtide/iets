# --strict | deepSeq and == go through a set in the order in which Nix made the names, so warnings and errors need this order
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000); warm = builtins.deepSeq (builtins.genList work 200) 1;
  s = k: { zz = work k; b = builtins.trace "b ${toString k}" (work k); a = [ (work k) (builtins.trace "a ${toString k}" k) ]; m = { x = work k; }; };
  bad = { q = work 1; c = throw "c"; a2 = throw "a2"; };
in [ warm (builtins.deepSeq (s 1) 1) (s 2 == s 3) (s 4 == s 4) (builtins.tryEval (builtins.deepSeq bad 1)) ]
