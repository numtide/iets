# --strict --json | a helper has the message of a value that Nix does not need there, and another evaluation needs it or not
let
  inherit (builtins) bitAnd deepSeq foldl' genList seq throw trace tryEval;
  slow = i: n: foldl' (a: b: a + b) i (genList (x: x) n);
  one = compare: i: let
    v = trace "m${toString i}" (i + 0);
  in [
    (tryEval (deepSeq [ (seq (slow i 20000) (throw "x")) v ] 1)).success
    (seq (slow i 2000) (compare i v))
  ];
  # Nix needs the message.
  same-names = i: v: { a = v; z = slow i 100; } == { a = i; z = slow i 101; };
  # Nix compares no value.
  other-names = i: v: { kz = slow i 100; ka = v; } == { ky = 1; ka = i; };
  # Each evaluation that needs the messages fails.
  fails = i: let
    set = { "${"u" + toString 6}" = slow 6 3; "${"e" + toString 6}" = trace "e${toString i}" 6; k = 1; };
    fail = deepSeq [ (slow 7 3) { "k${toString (slow 8 3)}" = trace "k${toString i}" 8; } (set == { k = 2; } // set) (throw "a") ] 1;
  in genList (k: (tryEval (if bitAnd k 1 == 0 then fail else seq (slow k 3) fail)).success) 9;
in [
  (map (one same-names) (genList (x: x) 400))
  (map (one other-names) (genList (x: 1000 + x) 400))
  (map fails (genList (x: 2000 + x) 100))
]
