# a loop with two numbers
# memory 397
let
  go = i: sum: if i == 0 then sum else go (i - 1) (sum + i);
  round = sum: i: sum + go 9000 0;
in
builtins.foldl' round 0 (builtins.genList (i: i) 1200)
