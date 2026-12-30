# --json --strict --show-trace | messages of values that helpers evaluate: each as often as in Nix, and none of a value that Nix does not reach
# one-pass
let
  inherit (builtins) addErrorContext concatMap deepSeq elem filter foldl' genList listToAttrs mapAttrs sort toJSON toString trace tryEval warn;
  work = i: foldl' (a: b: a + b) i (genList (x: x) 300);
  shared = {
    w = warn "shared" (work 1);
    t = trace "shared set" { x = work 2; y = [ (work 3) ]; };
    bad = trace "shared bad" (throw "bad");
  };
  item = i:
    if i / 7 * 7 == i then warn "w${toString i}" (work i)
    else if i / 11 * 11 == i then trace "t${toString i}" { "${trace "name" "a"}${toString (work i)}" = i; b = shared.w; }
    else if i / 13 * 13 == i then (tryEval (trace "caught ${toString i}" (throw "x"))).success
    else if i / 17 * 17 == i then addErrorContext (trace "never" "context") shared.t
    else if i / 19 * 19 == i then (tryEval (deepSeq [ (trace "before" i) shared.bad (trace "never" i) ] 1)).success
    else [ (work i) shared.w ];
  set = start: listToAttrs (genList (i: { name = "n${toString (i * 7919 / 100)}-${toString i}"; value = item (start + i); }) 100);
  list = start: genList (i: item (start + i)) 100;
  unused = map (i: trace "never" (work i)) (list 900);
  a = set 1;
  b = set 200;
in
[
  (deepSeq a 1)
  (a == mapAttrs (n: v: v) a)
  (set 100 == set 100)
  (b == b // { zz = trace "never" 1; } )
  (toJSON (set 300) == toJSON (set 300))
  (foldl' (n: x: n + (if x == true then 1 else 2)) 0 (list 400))
  (map toJSON (sort (x: y: trace "sorts" (toJSON x < toJSON y)) (genList item 8)))
  (concatMap (x: [ (x == 1) ]) (list 500))
  (elem "x" (list 600))
  (builtins.length (filter (x: x == false) (list 700)))
  (tryEval (set 800 == set 800 // { "0" = throw "x"; }))
  (builtins.length unused)
]
