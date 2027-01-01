# --strict --json | the order of Nix for the pairs of two sets with many names that nobody has made before
let
  inherit (builtins) genList listToAttrs;
  n = 40000;
  set = prefix: f: listToAttrs (genList (i: { name = "${prefix}${toString i}"; value = f i; }) n);
  more = prefix: f: set prefix f // { other = f 1; };
in [
  (set "a" (i: i) == set "a" (i: i + 0))
  (set "b" (i: i) == set "b" (i: if i == n - 1 then 0 else i))
  # Two different shapes
  (more "c" (i: i) == set "c" (i: i) // { other = 1; })
]
