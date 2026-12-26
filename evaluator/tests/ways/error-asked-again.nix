# --json --strict | tryEval of an error that a thunk has kept since a collection, and no other error came. A helper has run before
# often
# one-pass
let
  inherit (builtins) deepSeq elemAt genList length seq tryEval;
  # A loop without native code, so that a collection can free what is older than one step.
  quiet = n: found: if n == 0 then found else quiet (n - 1) (found + length [ n n ] - 2);
  tasks = genList (i: map (j: quiet 5 j) (genList (j: i + j) 20)) 30;
  kept = genList (i: throw "kept ${toString i}") 40;
  ask = i: (tryEval (elemAt kept i)).success;
  go = i: found: if i == 40 then found else if ask i then "wrong" else go (i + 1) (quiet 40 found + 1);
in
seq (deepSeq tasks 1) [ (go 0 0) (quiet 2000 1) (go 0 0) (quiet 3000 2) (go 0 0) ]
