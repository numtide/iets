# --json --strict | two warnings inside a value that several threads walk have the order of Nix
# again order
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 20000);
  warm = builtins.deepSeq (builtins.genList work 400) 1;
  item = i: { v = if i == 30 then builtins.warn "first" (work i) else work i; w = if i == 200 then builtins.warn "second" i else i; };
  all = builtins.genList item 300;
in
builtins.seq warm (builtins.deepSeq all 1)
