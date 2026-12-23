# --strict | first argument first: removeAttrs intersectAttrs catAttrs concatStringsSep split match substring replaceStrings hashString compareVersions bitAnd seq
let t = builtins.trace; b = builtins; in [
  (b.removeAttrs (t "r1" { a = 1; }) (t "r2" [ "a" ])) (b.intersectAttrs (t "i1" { a = 1; }) (t "i2" { a = 2; })) (b.catAttrs (t "c1" "a") (t "c2" [ { a = 1; } ]))
  (b.concatStringsSep (t "s1" ",") (t "s2" [ "a" "b" ])) (b.split (t "p1" "a") (t "p2" "bab")) (b.match (t "m1" "a") (t "m2" "a")) (b.substring (t "u1" 0) (t "u2" 1) (t "u3" "abc"))
  (b.replaceStrings (t "e1" [ "a" ]) (t "e2" [ "b" ]) (t "e3" "aa")) (b.hashString (t "h1" "md5") (t "h2" "")) (b.compareVersions (t "v1" "1") (t "v2" "2")) (b.bitAnd (t "b1" 1) (t "b2" 3)) (b.seq (t "q1" 1) (t "q2" 2))
]
