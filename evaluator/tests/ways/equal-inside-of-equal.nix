# --strict | a comparison goes on after a deeper level of it has freed and moved something
let
  compare =
    s:
    let
      dead = builtins.genList (i: [ i s ]) 200000;
      size = i: builtins.length (builtins.genList (x: x) (50000 + i));
      make = _: [
        (builtins.genList size 200)
        [ (s + 1) [ (s + 2) "a${toString s}" ] (builtins.genList size 200) ]
        { a = [ s ]; b = [ s "x" ]; }
        "end${toString s}"
        (s + 5)
      ];
      a = make 1;
      b = make 2;
    in
    builtins.seq (builtins.length (builtins.filter (l: builtins.length l == 2) dead)) (a == b);
in
map compare (builtins.genList (i: i) 2)
