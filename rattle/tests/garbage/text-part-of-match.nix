# the group of a match in a large text
# memory 605 the first collection is at 512 MB
let
  large = i: builtins.concatStringsSep "" (builtins.genList (j: "${toString (i * 100000 + j)} 0123456789") 10000);
  part = i: builtins.head (builtins.match "(.{200}).*" (builtins.substring 0 100000 (large i)));
  parts = builtins.genList part 2000;
in
builtins.foldl' (sum: part: sum + builtins.stringLength part) 0 (builtins.deepSeq parts parts)
