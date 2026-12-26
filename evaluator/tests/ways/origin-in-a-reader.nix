# --json --strict | the origin of a set that only a waiting `__lineOfPosition` keeps, over collections
# often
let g = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i - i) 30);
  names = i: [ { name = "a${toString i}"; value = [ i ]; }
    { name = "b${toString i}"; value = [ i ]; }   { value = 1;
     name = "c"; } ];
  p = i: builtins.unsafeGetAttrPos "a${toString i}" (builtins.listToAttrs (names i));
  q = i: builtins.unsafeGetAttrPos "c" (builtins.listToAttrs (names i));
in builtins.genList (i: let x = p i; y = q (i + 20); in builtins.seq x (builtins.seq y (builtins.seq (g 1) (builtins.seq (names 5) (builtins.seq (p 60) (builtins.seq (g 2) [ x.line x.column y.line y.column ])))))) 5
