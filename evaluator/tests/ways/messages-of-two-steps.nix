# --strict --json | a value that two steps of a comparison use: each message comes one time
let
  inherit (builtins) attrNames bitAnd foldl' genList seq trace;
  slow = i: n: foldl' (a: b: a + b) i (genList (x: x) n);
  s = toString;
  one = i: let
    work = slow i 3000;
    v = trace "m${s i}" (slow i 100);
    x = seq work { "${"z" + s i}" = v; "${"a" + s i}" = v; };
    y = seq work { "${"z" + s i}" = slow i 100 + 5; "${"a" + s i}" = slow i 100; };
  in x == y;
  two = i: attrNames { "${"a" + s i}" = 1; };
  part = f: j: map (k: f (j * 100 + k)) (genList (x: x) 10);
in map (j: part (if bitAnd j 1 == 0 then one else two) (j / 2)) (genList (x: x) 160)
