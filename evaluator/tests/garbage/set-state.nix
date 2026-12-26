# a large set as the state of a loop that changes one of its values
# memory 118
let
  inherit (builtins) attrValues foldl' genList listToAttrs seq;
  start = size: listToAttrs (genList (i: { name = "r${toString i}"; value = 0; }) size);
  step = size: set: i: let
      name = "r${toString (i - i / size * size)}";
      value = set.${name} + i;
    in
    seq value (set // { ${name} = value; });
  sum = size: foldl' (a: b: a + b) 0 (attrValues (foldl' (step size) (start size) (genList (i: i) 40000)));
in
map sum [ 8 100 200 1000 ]
