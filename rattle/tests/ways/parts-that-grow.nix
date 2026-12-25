# --strict | parts of large texts and lists live alone, grow, are cut again and are equal to copies
# often
let
  garbage = k: builtins.foldl' (a: i: a + builtins.stringLength (toString i)) k (builtins.genList (i: i) 800);
  text = k: builtins.foldl' (a: i: a + "line ${toString (i * k)} é\n") "" (builtins.genList (i: i) 300);
  part = k: builtins.substring (400 + k) 300 (text k);
  step = t: k: builtins.seq (garbage k) (builtins.substring (k * 3) (200 + k) (t + "-${toString k}-" + t + t));
  chain = k: builtins.foldl' step (part k) (builtins.genList (i: i) 25);
  list = k: builtins.foldl' (a: i: a ++ [ (i * k) { v = i; } ]) [ ] (builtins.genList (i: i) 200);
  drop = n: l: if n == 0 then l else drop (n - 1) (builtins.tail l);
  lpart = k: let l = drop (150 + k) (list k); in builtins.seq l (builtins.seq (garbage k) l);
  lstep = l: k: builtins.seq (garbage k) (drop (20 + k) (l ++ [ k (toString k) ] ++ builtins.genList (i: i + k) 20));
  lchain = k: builtins.foldl' lstep (lpart k) (builtins.genList (i: i) 10);
  split = k: builtins.filter builtins.isString (builtins.split "\n" (text k));
  lines = k: let l = map (s: s + s + s + s + s + s + s + s + s + s + s + s) (split k); in map (builtins.substring 1 140) l;
in map (k: [
  (chain k) (builtins.hashString "sha256" (chain (k + 1))) (chain k == chain k) (lchain k) (builtins.length (lpart k))
  (builtins.hashString "sha256" (builtins.concatStringsSep "" (lines k))) (builtins.elemAt (lines k) 17)
  (drop 30 (lpart k) == drop 30 (lpart k)) (builtins.match ".*(line ${toString (299 * k)}[^z]*)$" (text k))
]) [ 1 2 3 7 ]
