# small parts of large texts, which live longer than the texts
# memory 605 the first collection is at 512 MB
let
  large = i: builtins.concatStringsSep "" (builtins.genList (j: "${toString (i * 100000 + j)} 0123456789") 10000);
  parts = builtins.genList (i: builtins.substring 1000 200 (large i)) 4000;
in
builtins.foldl' (sum: part: sum + builtins.stringLength part) 0 (builtins.deepSeq parts parts)
