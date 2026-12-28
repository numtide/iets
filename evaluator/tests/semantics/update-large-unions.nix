# --strict | a union of two sets that are themselves unions of large sets, before and after somebody reads their names
let
  update = a: b: a // b;
  names = from: to: map (i: "n${toString i}") (builtins.genList (i: from + i) (to - from));
  set = value: from: to: builtins.listToAttrs (map (name: { inherit name value; }) (names from to));
  one = update (set 1 0 200) (set 2 100 300);
  two = update (set 3 250 450) (set 4 400 600);
  both = update one two;
  again = update (update one two) (update two one);
  # The second layer of both is the same set, and the first ones have the same number of names.
  last = set 5 1000 1200;
  left = update (set 6 0 200) last;
  right = update (set 7 400 600) last;
  has = s: map (name: s ? ${name}) [ "n0" "n199" "n400" "n599" "n1000" ];
  count = value: s: builtins.length (builtins.filter (name: s.${name} == value) (builtins.attrNames s));
  counts = s: [ (builtins.length (builtins.attrNames s)) (count 1 s) (count 2 s) (count 3 s) (count 4 s) ];
in
[
  both.n0
  both.n299
  both.n599
  (both ? n600)
  (counts both)
  (counts one)
  (counts two)
  (counts (update one two))
  (counts again)
  (update one two == both)
  (update (update { } one) (update two { }) == both)
  (count 6 left)
  (count 7 right)
  (count 5 right)
  (has left)
  (has right)
]
