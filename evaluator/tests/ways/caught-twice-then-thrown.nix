# --strict --show-trace | the lines around an error that is caught a second time are not in the third trace
# fails
# again order
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 300);
  shared = assert false; 1;
  item = i: [
    (builtins.tryEval shared).success
    (let again = builtins.tryEval (builtins.deepSeq [ (builtins.addErrorContext "around the second" shared) (work i) ] 1); in if again.success then 1 else shared)
  ];
in
[ (map work (builtins.genList (i: i) 60)) (item 1) ]
