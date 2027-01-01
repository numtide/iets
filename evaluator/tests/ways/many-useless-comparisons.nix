# --strict --json | helpers compare pairs of which Nix compares only the first value: each time is short, and all of them together are not
let
  inherit (builtins) concatStringsSep deepSeq foldl' genList hashString tryEval;
  numbers = genList (x: x);
  large = concatStringsSep "" (genList (_: "0123456789abcdef") 200000);
  slow = i: hashString "sha512" large;
  count = is: n: foldl' (a: k: if is k then a + 1 else a) 0 (numbers n);
  # Nix takes `first` first, because of its place in this file.
  pair = i: { first = throw "x"; zz = slow i; };
  set = i: s: { first = i; zz = slow (i + s); };
  differ = j: count (k: set (j * 1000 + k) 1 == set (j * 1000 + k + 1) 2) 200;
  fails = j: count (k: (tryEval (deepSeq (pair (j * 100 + k)) 1)).success) 100;
in [ (map slow (numbers 40)) ] ++ map differ (numbers 400) ++ map fails (numbers 800)
