# the items of two lists that `==` and `<` compare
# memory 605 the first collection is at 512 MB
let
  item = k: i: builtins.length (builtins.filter (x: x != k) (builtins.genList (j: i + j) 5000));
  list = k: builtins.genList (item k) 3000;
in
[
  (list (-1) == list (-2))
  (list (-1) < list (-2))
]
