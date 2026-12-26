# Pseudo-random operations on sets around the border where `//` makes an overlay. The result is a list of checksums.
{ steps, seed }:
let
  inherit (builtins) attrNames attrValues elemAt filter foldl' genList intersectAttrs length listToAttrs mapAttrs removeAttrs;
  modulo = a: b: a - a / b * b;
  next = x: modulo (x * 48271) 2147483647;
  sizes = [ 1 2 5 30 100 255 256 257 400 ];
  numbers = from: count: foldl' (list: _: list ++ [ (next (elemAt list (length list - 1))) ]) [ (next from) ] (genList (i: i) count);
  name = x: "n${toString (modulo x 900)}";
  fresh = x: listToAttrs (map (y: { name = name y; value = modulo y 1000; }) (numbers x (elemAt sizes (modulo x 9))));
  sum = set: foldl' (all: key: modulo (all * 31 + set.${key} + length (filter (c: c == "n1") [ key ])) 1000003) 7 (attrNames set);
  sumOfValues = set: foldl' (all: value: modulo (all * 31 + value) 1000003) 7 (attrValues set);
  step = state: _:
    let
      r = numbers state.x 6;
      pick = i: elemAt state.sets (modulo (elemAt r i) (length state.sets));
      a = pick 1;
      b = pick 2;
      made = elemAt [
        (fresh (elemAt r 3))
        (a // b)
        (b // a // fresh (elemAt r 3))
        (a // { ${name (elemAt r 3)} = 5; })
        ({ ${name (elemAt r 3)} = 6; } // { ${name (elemAt r 4)} = null; } // a // { ${name (elemAt r 4)} = 8; })
        (mapAttrs (key: value: modulo (value * 3 + (if key < "n5" then 1 else 2)) 1000) a)
        (removeAttrs a (map name (numbers (elemAt r 3) 40)))
        (intersectAttrs a b)
        (foldl' (set: y: if modulo y 2 == 0 then set // { ${name y} = 1; } else { ${name y} = 2; } // set) a (numbers (elemAt r 3) 50))
      ] (modulo (elemAt r 0) 9);
      key = name (elemAt r 5);
      check = [ (length (attrNames made)) (sum made) (sumOfValues made) (made ? ${key}) (made.${key} or null) (made == a) (made == b // made) ];
      kept = if length state.sets < 12 then state.sets else builtins.tail state.sets;
    in
    builtins.deepSeq check { x = elemAt r 5; sets = kept ++ [ made ]; checks = state.checks ++ [ check ]; };
in
(foldl' step { x = seed; sets = [ { } ]; checks = [ ]; } (genList (i: i) steps)).checks
