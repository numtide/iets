# loops after three long chains that live
# memory 1249
let
  numbers = builtins.genList (i: i);
  sets = builtins.foldl' (next: v: { inherit v next; }) null (numbers 3000000);
  lists = builtins.foldl' (next: i: [ next i ]) [ ] (numbers 3000000);
  functions = builtins.foldl' (next: i: x: if x == i then next else x) (x: x) (numbers 2000000);
  waste = n: builtins.foldl' (a: k: a + builtins.length (builtins.genList (x: x + k) 1000)) 0 (numbers n);
  nth = n: chain: if n == 0 then chain.v else nth (n - 1) chain.next;
in
builtins.foldl' (all: next: builtins.seq next all) [
  (nth 9000 sets)
  (builtins.length lists)
  (functions 1999999 5)
  (waste 30000)
  sets.next.next.v
] [ sets lists functions (waste 40000) ]
