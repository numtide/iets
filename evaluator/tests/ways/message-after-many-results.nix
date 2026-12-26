# --json --strict | a warning between two results comes one time, and later results need its value
# often
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 50);
  late = builtins.trace "once" (work 1);
  item = i: if i < 45 then { v = work i; } else { v = late + i; w = work i; };
in builtins.genList item 90
