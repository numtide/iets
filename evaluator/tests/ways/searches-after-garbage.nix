# --strict | the last searches in sets are not those of a set that had the same place before
# often
let
  inherit (builtins) bitAnd bitXor foldl' genList length listToAttrs mapAttrs elemAt;
  range = genList (i: i);
  big = listToAttrs (genList (i: { name = "n${toString i}"; value = i; }) 300);
  one = i: listToAttrs [ { name = "n${toString i}"; value = 1000 + i; } ];
  names = [ "n5" "n3" "y" "n5" "n6" "y" "n7" "n8" "n9" "n5" ];
  search = i: let set = ((big // one i) // one (i + 1)) // { y = i; }; in foldl' (a: name: a * 2 + set.${name}) 0 names;
  small = { a = 1; b = 20; c = 300; d = 4000; };
  sum = set: (set.a or 0) + (set.b or 0) + (set.c or 0) + (set.d or 0);
  # The set without some names is made from a plan, which belongs to the list of these names.
  remove = i: let list = [ (elemAt [ "a" "b" "c" "d" ] (bitAnd i 3)) ]; in builtins.seq (length list) (sum (removeAttrs small list) + sum (removeAttrs small list));
  all = f: foldl' (a: i: bitXor (bitAnd (a * 3) 1048575) (f i)) 0 (range 60);
in { search = all search; remove = all remove; }
