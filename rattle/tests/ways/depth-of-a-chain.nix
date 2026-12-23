# --json --strict | each value needs the one before, so Nix reaches max-call-depth, in each order of the items
# fails
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  xs = builtins.genList (i: if i == 0 then 0 else builtins.elemAt xs (i - 1) + 1) 9000;
  f = i: builtins.seq (work i) (builtins.elemAt xs (8999 - i));
in [ warm (builtins.deepSeq (map f (builtins.genList (i: i * 10) 800)) 1) ]
