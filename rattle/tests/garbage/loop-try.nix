# tryEval of many values, half of them with an error
# memory 131 the 200,000 errors stay with their thunks
let
  inherit (builtins) foldl' genList tryEval;
  one = i: tryEval (if i / 2 * 2 == i then throw "item ${toString i} is even" else i);
in
foldl' (sum: i: let result = one i; in if result.success then sum + result.value else sum + 1) 0 (genList (i: i) 400000)
