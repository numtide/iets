# --strict | a helper does not evaluate a failure again in each level of a chain
# Each derivation needs the one before it, and the first one fails. All have the name of a good one, so the evaluator looks for an equal one
# first.
let
  inherit (builtins) elemAt foldl' genList seq tryEval;
  drv = more: derivation ({ name = "x"; system = "s"; builder = "/b"; } // more);
  chain = genList (i: drv { before = if i == 0 then throw "the first one" else elemAt chain (i - 1); }) 50;
  work = foldl' (a: i: a + i) 0 (genList (i: i) 300000);
in seq (drv { }).outPath ([ work ] ++ map (i: (tryEval (elemAt chain i).outPath).success) [ 49 48 47 46 ])
