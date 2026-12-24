# --strict | parts of a text keep the text that they show, also when another thread made it
# often
let
  inherit (builtins) deepSeq elemAt foldl' genList hashString length substring tail toJSON;
  range = genList (i: i);
  waste = i: length (genList (x: x) i);
  long = i: builtins.concatStringsSep "-" (genList (k: "${toString i}abc${toString k}") 100);
  texts = genList (i: builtins.seq (waste i) (long i)) 60;
  parts = genList (i: substring 10 300 (elemAt texts i)) 60;
  tails = genList (i: tail (genList (k: substring (k + 1) 140 (elemAt parts i)) 20)) 60;
  near = list: k: elemAt list (k - k / 60 * 60);
  hash = hashString "md5";
  some = i: let list = genList (k: [ (near parts (k + i)) (near tails (k + i)) ]) 12; in deepSeq list (hash (toJSON list));
in foldl' (a: i: builtins.seq (deepSeq (genList (x: [ x (waste x) ]) 30) 1) (hash (a + some i))) "" (range 60)
