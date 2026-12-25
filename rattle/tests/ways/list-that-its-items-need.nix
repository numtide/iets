# --strict | a list stays whole if only an item that a view of it shows needs it
# often
let
  inherit (builtins) elemAt foldl' genList head length tail;
  range = genList (i: i);
  rest = n: list: foldl' (l: _: tail l) list (range n);
  waste = i: length (genList (x: [ x i ]) 40);
  sum = foldl' (a: x: a + x.v) 0;
  one = i:
    let
      short = let list = genList (k: { v = i * k; all = list; }) 200; in rest 150 list;
      now = foldl' (a: x: a + length x.all) 0 short;
    in builtins.seq (now + waste i) (builtins.seq (waste (i + 1)) (sum short * 100000 + sum (head short).all + waste i + (elemAt (head short).all i).v));
in map one (range 40)
