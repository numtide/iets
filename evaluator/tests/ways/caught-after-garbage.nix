# --strict | `tryEval` keeps its value, and a caught error its thunk, while a collection moves them
# fails
# often
let
  inherit (builtins) elemAt foldl' genList length tryEval;
  range = genList (i: i);
  work = k: foldl' (a: i: a + i) k (range 20);
  # Nothing needs the list any more when `tryEval` starts, but it lies before the argument.
  value = i: let list = range (i + 20); r = tryEval (if work i == 0 then { } else { a = [ (work i) ]; }); in
    if work i + elemAt list 7 + length list == 0 then [ ] else if r.success then [ r.value.a ] else [ ];
  # The main thread evaluates them, because nothing gives the items of `foldl'` to helpers.
  items = genList (i: { bad = if builtins.bitAnd i 1 == 0 then throw "bad" else work i; }) 100;
  count = foldl' (n: item: if (tryEval item.bad).success then n + work n - work n else n + 1 + work n - work n) 0;
  waste = foldl' (a: i: a + work i) 0 (range 1000);
  # The last error needs all items again, if the evaluator has to find its trace.
  last = if count items + waste == 0 then 0 else throw "${toString (count items)} are bad";
in [ (map value (range 60)) (count items) waste last ]
