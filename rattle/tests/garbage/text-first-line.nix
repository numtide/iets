# the first line of many texts
# memory 605 the first collection is at 512 MB
let
  number = i: j: "${toString (i * 100000 + j)} 0123456789012345678901234567890123456789";
  text = i: builtins.concatStringsSep "\n" (builtins.genList (number i) 2000);
  lines = builtins.genList (i: builtins.substring 0 130 (text i)) 15000;
in
builtins.foldl' (sum: line: sum + builtins.stringLength line) 0 (builtins.deepSeq lines lines)
