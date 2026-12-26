# --strict | builtins keep their words while the items that they evaluate make garbage
# often
let
  inherit (builtins) catAttrs concatStringsSep foldl' genList genericClosure map substring tryEval;
  work = k: foldl' (a: i: a + i) k (genList (i: i) 9);
  range = genList (i: i);
  text = i: concatStringsSep ("s" + toString (work i) + "e") (map (k: "a${toString (work k)}") (range 5));
  # This text stays where it is until all other items are there.
  long = i: concatStringsSep "<${toString (work i)}>" ([ (toString (work i)) (concatStringsSep "" (genList (k: "${toString (work (i + k))}, with some words;") 60)) ] ++ map (k: toString (work k)) (range 6));
  found = i: catAttrs "a" (map (k: if work k == 0 then { } else { a = [ (work (i + k)) ]; }) (range 9));
  key = i: concatStringsSep "-" ([ (toString (work i)) ] ++ genList (k: "0123456789") 9);
  closure = i: map (e: substring 0 6 e.key) (genericClosure { startSet = [ { key = key i; } ]; operator = e: map (k: { key = key (i + k); }) (range 4); });
  caught = i: let r = tryEval (if work i == 0 then { } else { a = [ i ]; b = work i; }); in [ r.success (work 1) r.value.a r.value.b ];
  # Keys that are lists are in a tree.
  closureOfLists = i: map (e: e.key) (genericClosure { startSet = [ { key = [ (work i) ]; } ]; operator = e: map (k: { key = [ (work (i + k)) (toString k) ]; }) (range 4); });
in map (i: [ (text i) (builtins.hashString "md5" (long i)) (found i) (closure i) (closureOfLists i) (caught i) ]) (range 8)
