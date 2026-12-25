# --strict --show-trace | the last question for an error that a thunk keeps, after much garbage and many other errors
# fails
# often
let
  inherit (builtins) genList listToAttrs tryEval;
  work = k: builtins.foldl' (a: i: a + i) k (genList (i: i - i) 40);
  dead = k: genList (i: (tryEval (builtins.addErrorContext "while ${toString i}" (throw "dead ${toString (work i)}"))).success) k;
  # They live until the end, and the ones between them go away.
  item = i: {
    name = "e${toString i}";
    value = if i / 3 * 3 == i then builtins.addErrorContext "item ${toString i}" (throw "kept ${toString i}") else work i;
  };
  kept = listToAttrs (genList item 60);
  ask = i: [ (tryEval kept."e${toString i}").success (dead 9) ];
in
builtins.seq (genList ask 60 == genList ask 60) (builtins.addErrorContext "at last" kept.e33)
