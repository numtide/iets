# --json --strict | the line of a position that nobody has read yet keeps the list from which `listToAttrs` made the names
# often
let
  garbage = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i - i) 30);
  items = i: [ { name = "a${toString i}"; value = [ i ]; }
    { name = "b${toString i}"; value = [ i ]; }   { value = 1;
     name = "c"; } ];
  first = i: builtins.unsafeGetAttrPos "a${toString i}" (builtins.listToAttrs (items i));
  last = i: builtins.unsafeGetAttrPos "c" (builtins.listToAttrs (items i));
  one = i: let x = first i; y = last (i + 20); after = v: builtins.seq x (builtins.seq y (builtins.seq (garbage 1) v)); in
    after (builtins.seq (items 5) (builtins.seq (first 60) (builtins.seq (garbage 2) [ x.line x.column y.line y.column ])));
in builtins.genList one 12
