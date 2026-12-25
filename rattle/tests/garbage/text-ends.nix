# The first and the last part of many long texts.
let
  text = i: builtins.concatStringsSep "" (builtins.genList (j: "${toString (i * 1000 + j)}-abcdefghijklmnopqrstuvwxyz") 3000);
  ends =
    i:
    let
      t = text i;
    in
    {
      first = builtins.substring 0 130 t;
      last = builtins.substring (builtins.stringLength t - 130) 130 t;
    };
  length = x: builtins.stringLength x.first + builtins.stringLength x.last;
  all = map (
    i:
    let
      x = ends i;
    in
    builtins.seq (length x) x
  ) (builtins.genList (i: i) 6000);
in
builtins.foldl' (a: x: a + length x) 0 (builtins.deepSeq all all)
