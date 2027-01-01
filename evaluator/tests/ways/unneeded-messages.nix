# --strict --json | helpers keep long messages that Nix never prints
# memory threads 1100
# memory race 1100
let
  inherit (builtins) concatStringsSep deepSeq filter foldl' genList length trace tryEval;
  sum = n: foldl' (a: b: a + b) 0 (genList (x: x) n);
  text = i: concatStringsSep "" (genList (_: "0123456789") 30000) + toString i;
  messages = i: genList (trace (text i)) 30;
  fails = i: if sum 1500000 < 0 then i else throw "first";
in length (filter (i: (tryEval (deepSeq ([ (fails i) ] ++ genList (j: messages (i * 8 + j)) 8) 1)).success) (genList (x: x) 24))
