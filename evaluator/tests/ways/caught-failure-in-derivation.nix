# --strict | a derivation is good when an attribute catches the failure of another derivation
# All have the name of a good one, so the evaluator looks for an equal one first.
let
  inherit (builtins) elemAt foldl' genList seq tryEval;
  drv = more: derivation ({ name = "x"; system = "s"; builder = "/b"; } // more);
  is_good = i: (tryEval (drv { fails = throw "bad ${toString i}"; }).outPath).success;
  outer = genList (i: drv { before = is_good i; after = "a${toString i}"; }) 200;
  work = foldl' (a: i: a + i) 0 (genList (i: i) 300000);
in seq (drv { }).outPath ([ work ] ++ genList (i: tryEval (elemAt outer (199 - i)).drvPath) 200)
