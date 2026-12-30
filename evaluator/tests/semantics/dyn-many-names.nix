# --strict | many dynamic names in one literal, with null names between them, their order, their places and their functions
let
  inherit (builtins) attrNames attrValues concatStringsSep filter foldl' functionArgs genList length listToAttrs toString unsafeGetAttrPos;
  at = n: s: let p = unsafeGetAttrPos n s; in if p == null then n else "${toString p.line}:${toString p.column}";
  none = null;
  four = i: { "d${toString i}" = i; ${none} = throw "no name"; "a${toString i}" = i + 1;
    "c${toString i}" = i + 2; "b${toString i}" = i + 3; };
  mixed = i: { z = i; ${none} = 1; "k${toString i}" = i; m = 2;
    "a${toString i}" = x: x + i; ${none} = 2; };
  own = i: rec { a = i; "b${toString i}" = a + 1; c = a + 2; ${none} = a; "d${toString i}" = c; };
  nulls = i: { ${none} = i; ${none} = i; };
  added = i: { x = 1; y = 2; } // { "a${toString i}" = i; "b${toString i}" = i; };
  long = i: {
    "a${toString i}" = 1; "b${toString i}" = 2; "c${toString i}" = 3; "d${toString i}" = 4; "e${toString i}" = 5; "f${toString i}" = 6;
    "g${toString i}" = 1; "h${toString i}" = 2; "i${toString i}" = 3; "j${toString i}" = 4; "k${toString i}" = 5; "l${toString i}" = 6;
    "m${toString i}" = 1; "n${toString i}" = 2; "o${toString i}" = 3; "p${toString i}" = 4; "q${toString i}" = 5; "r${toString i}" = 6;
    "s${toString i}" = 1; "t${toString i}" = 2; "u${toString i}" = 3; "v${toString i}" = 4; "w${toString i}" = 5; "x${toString i}" = 6;
    "a1${toString i}" = 1; "b1${toString i}" = 2; "c1${toString i}" = 3; "d1${toString i}" = 4; "e1${toString i}" = 5; "f1${toString i}" = 6;
    "g1${toString i}" = 1; "h1${toString i}" = 2; "i1${toString i}" = 3; "j1${toString i}" = 4; "k1${toString i}" = 5; "l1${toString i}" = 6;
    "m1${toString i}" = 1; "n1${toString i}" = 2; "o1${toString i}" = 3; "p1${toString i}" = 4; "q1${toString i}" = 5; "r1${toString i}" = 6;
    "s1${toString i}" = 1; "t1${toString i}" = 2; "u1${toString i}" = 3; "v1${toString i}" = 4; "w1${toString i}" = 5; "x1${toString i}" = 6;
    "a2${toString i}" = 1; "b2${toString i}" = 2; "c2${toString i}" = 3; "d2${toString i}" = 4; "e2${toString i}" = 5; "f2${toString i}" = 6;
    "g2${toString i}" = 1; "h2${toString i}" = 2; "i2${toString i}" = 3; "j2${toString i}" = 4; "k2${toString i}" = 5; "l2${toString i}" = 6;
    "m2${toString i}" = 1; "n2${toString i}" = 2; "o2${toString i}" = 3; "p2${toString i}" = 4; "q2${toString i}" = 5; "r2${toString i}" = 6;
    "s2${toString i}" = 1; "t2${toString i}" = 2; "u2${toString i}" = 3; "v2${toString i}" = 4; "w2${toString i}" = 5; "x2${toString i}" = 6;
  };
  # So many that the evaluator no longer keeps how to make each of them.
  use = make: foldl' (n: i: n + length (attrNames (make i))) 0 (genList (i: i) 9000);
  show = i: s: [ (concatStringsSep " " (attrNames s)) (map (n: at n s) (attrNames s)) ];
  wide = { ${none} = 1; "q" = 1; } // listToAttrs (genList (i: { name = "n${toString i}"; value = i; }) 400);
in
[ (use four) (use mixed) (use own) (use added) (use nulls) (use (i: { "one${toString i}" = i; })) ]
++ map (make: show 9001 (make 9001)) [ four mixed own added nulls ]
++ [
  (attrValues (four 9002)) ((mixed 3).a3 4) (attrValues (own 9002)) (attrValues (long 9002)) (length (attrNames (long 9003)))
  (nulls 1 == { }) (four 5 == four 5) (length (attrNames ({ inherit wide; "x${toString 1}" = 1; "y${toString 1}" = 1; }.wide // four 7)))
]
