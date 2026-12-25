# independent parts that make garbage while much else lives
# memory 1505 the goal is at most 1.3 times the memory of Nix
let
  live = builtins.genList (i: { a = i; b = toString i; }) 3000000;
  sum = k: a: a + builtins.length (builtins.genList (x: x + k) 1000);
  part = i: builtins.foldl' (a: k: sum k a) 0 (builtins.genList (k: k) 10000);
in
builtins.seq (builtins.deepSeq live 1) [
  (builtins.genList part 32)
  (builtins.length (builtins.deepSeq live live))
]
