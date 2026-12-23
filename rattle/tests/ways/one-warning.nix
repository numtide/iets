# --json --strict | a warning inside a value that several threads walk
# parallel
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  item = i: { v = work i; w = if i == 150 then builtins.warn "careful" i else i; };
  all = builtins.genList item 300;
in
builtins.seq warm [ (builtins.deepSeq all 1) (all == builtins.genList item 300) ]
