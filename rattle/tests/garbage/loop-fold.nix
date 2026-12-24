# foldl' over many numbers, with large numbers and floating ones
# memory 542 each number has a cell and a frame, and nobody frees them
let
  inherit (builtins) foldl' genList bitAnd bitXor;
  random = state: i: bitAnd (state * 1103515245 + 12345) 2147483647;
  mean = foldl' (sum: i: sum + i * 0.5) 0.0 (genList (i: i) 2000000);
in
[ (foldl' random 1 (genList (i: i) 3000000)) (foldl' bitXor 0 (genList (i: i * 1000003) 2000000)) mean ]
