# --json --strict | errors that thunks keep, and garbage after them: an error comes again with its own text and position
# often
let
  inherit (builtins) genList tryEval;
  work = k: builtins.foldl' (a: i: a + i) k (genList (i: i - i) 40);
  dead = k: genList (i: (tryEval (builtins.addErrorContext "while ${toString i}" (throw "dead ${toString (work i)}"))).success) k;
  # They live until the end, and the ones between them go away.
  kept = genList (i: if i / 3 * 3 == i then throw "kept ${toString i}" else work i) 60;
  ask = i: (tryEval (builtins.elemAt kept i)).success;
  assertions = genList (i: { a = assert work i == -1; 1; b = work i; }) 20;
in
{
  first = genList (i: [ (ask i) (dead 4) ]) 60;
  again = genList ask 60;
  assertions = map (x: [ (tryEval x.a) x.b (tryEval x.a).success ]) assertions;
  late = genList (i: [ (tryEval (map (x: x + 1) kept == map (x: x + 1) kept)).success (dead 2) ]) 10;
}
