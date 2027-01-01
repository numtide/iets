# --strict --json | `==` for two places with the same value: if both are one cell for Nix, it does not look at the value, and no message comes
let b = builtins; slow = i: n: b.foldl' (a: c: a + c) i (b.genList (x: x) n);
  forms = i: let
    mk = k: { ${"a"} = b.trace "m${k}${toString i}" (slow i 300); z = 1; };
    w = slow i 3000;
    f = s: t: [ s ] == [ t ];
  in b.seq w [
    (let s = mk "a"; t = s; in [ t ] == [ s ])
    (let s = mk "b"; r = { inherit s; t = s; }; in r == { inherit s; t = s; })
    (let s = mk "c"; in f s s)
    (let s = mk "d"; l = [ s s ]; in b.elemAt l 0 == b.elemAt l 1)
    (let s = mk "e"; l = [ s ]; in l ++ [ 1 ] == [ s 1 ])
    (let s = mk "f"; in b.elem s [ s ])
    (let s = mk "g"; l = b.filter (x: true) [ s ]; in l == [ s ])
    (let s = mk "h"; r = { x = s; } // { y = 1; }; in r == { x = s; y = 1; })
    (let s = mk "i"; r = b.listToAttrs [ { name = "x"; value = s; } ]; in r == { x = s; })
    (let s = mk "j"; r = b.mapAttrs (n: v: v) { x = s; }; in r == { x = s; })
    (let s = mk "k"; in map (x: x) [ s ] == [ s ])
    (let s = mk "l"; in b.attrValues { x = s; } == [ s ])
    (let s = mk "m"; r = { inherit (rec { y = s; }) y; }; in r == { y = s; })
    (let s = mk "n"; in with { q = s; }; [ q ] == [ s ])
    (let s = mk "o"; in ({ v ? s }: [ v ] == [ s ]) { })
    (let s = mk "p"; in (args@{ v }: [ args.v ] == [ s ]) { v = s; })
    (let s = mk "q"; in b.sort (x: y: true) [ s ] == [ s ])
    (let s = mk "r"; in (b.partition (x: true) [ s ]).right == [ s ])
    (let s = mk "s"; in b.concatLists [ [ s ] [ 2 ] ] == [ s 2 ])
    (let s = mk "t"; in (b.groupBy (x: "x") [ s ]).x == [ s ])
    (let s = mk "u"; in b.catAttrs "x" [ { x = s; } ] == [ s ])
    (let s = mk "v"; in b.genericClosure { startSet = [ { key = 1; inherit s; } ]; operator = x: [ ]; } == [ { key = 1; inherit s; } ])
    (let s = mk "w"; in b.zipAttrsWith (n: v: b.head v) [ { x = s; } ] == { x = s; })
    (let s = mk "x"; in b.intersectAttrs { x = 1; } { x = s; } == { x = s; })
    (let s = mk "y"; in b.removeAttrs { x = s; y = 1; } [ "y" ] == { x = s; })
    (let s = mk "z"; in b.tail [ 1 s ] == [ s ])
  ];
in map forms (b.genList (x: x) 30)
