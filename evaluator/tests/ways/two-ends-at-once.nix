# --strict | several threads add to the end of the same text or list at the same time, and only one of them gets the room
# parallel
let
  inherit (builtins) all concatLists elemAt foldl' genList substring stringLength toString;
  part = "0123456789012345678901234567890123456789";
  count = 30000;
  bases = genList (i: foldl' (a: b: a + b) (toString i) (genList (_: part) 8)) count;
  lists = genList (i: foldl' (a: b: a ++ [ b b b b ]) [ i ] (genList (k: k) 12)) count;
  ends = concatLists (genList (i: genList (k: elemAt bases i + toString k) 4) count);
  tails = concatLists (genList (i: genList (k: elemAt lists i ++ [ k ]) 4) count);
  isRight = n: let i = n / 4; k = n - i * 4; base = elemAt bases i; end = elemAt ends n; in end == base + toString k && substring (stringLength base) 9 end == toString k && elemAt tails n == elemAt lists i ++ [ k ];
in
builtins.deepSeq bases (builtins.deepSeq lists (builtins.deepSeq [ ends tails ] (all isRight (genList (n: n) (count * 4)))))
