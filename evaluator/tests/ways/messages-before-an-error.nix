# --strict --show-trace | the messages before an error, each one time, and only those before it
# fails
let
  inherit (builtins) deepSeq foldl' genList listToAttrs toString trace warn;
  work = i: foldl' (a: b: a + b) i (genList (x: x) 300);
  value = i: if i == 150 then warn "last" (1 + { }) else if i / 9 * 9 == i then trace "t${toString i}" { v = work i; } else work i;
  set = listToAttrs (genList (i: { name = "n${toString i}"; value = value i; }) 300);
  failed = deepSeq [ (trace "in a new list" 1) (trace "more" (work 2)) (throw "x") ] 1;
in
[ (map (i: (builtins.tryEval (if i / 2 * 2 == i then failed else deepSeq [ failed ] 1)).success) (genList (i: i) 40)) (builtins.tryEval (trace "first" (throw "x"))).success (deepSeq set 1) (trace "never" 1) ]
