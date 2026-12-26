# --strict | the number of a dead origin comes again while an outer value still needs its own one
# often
let
  mixed = i: builtins.listToAttrs [ { name = "a"; value = i; } ({ name = "b"; } // { value = i + 1; }) ];
  many = k: builtins.foldl' (a: i: a + (mixed i).b) k (builtins.genList (i: i) 300);
  at = n: s: let p = builtins.unsafeGetAttrPos n s; in if p == null then "-" else "${toString p.line}:${toString p.column}";
  keep = builtins.listToAttrs [
    { name = "outPath"; value = [ (many 1) (many 2) "x" ]; }
    ({ name = "c"; } // { value = 1; })
  ];
  later = map (i: let m = mixed i; in [ (many i) (at "a" m) (at "b" m) ]) (builtins.genList (i: i) 20);
in [ (toString keep) (many 3) (at "outPath" keep) (at "c" keep) later (at "c" (keep // { d = 1; })) (at "d" (keep // { d = many 4; })) ]
