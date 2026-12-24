# the first part of a text that `split` cuts
# memory 605 the first collection is at 512 MB
let
  large = i: builtins.concatStringsSep "" (builtins.genList (j: "${toString (i * 100000 + j)} 0123456789") 10000);
  text = i: toString i + builtins.substring 0 140 (large i) + ":" + large i;
  parts = builtins.genList (i: builtins.head (builtins.split ":" (text i))) 2000;
in
builtins.foldl' (sum: part: sum + builtins.stringLength part) 0 (builtins.deepSeq parts parts)
