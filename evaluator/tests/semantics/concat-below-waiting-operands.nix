# --strict | many operands of callers wait on the stack, at each offset, while a function that they call joins lists
let
  join = a: b: a ++ b;
  sum = n: if n == 0 then builtins.length (join [ 1 ] [ 2 3 ]) else n * 100 + (builtins.length (join [ n ] [ n n ]) + sum (n - 1));
  between = n: a: if n == 0 then [ a ] else [ a ] ++ between (n - 1) (a + 1) ++ [ n ];
  down = n: list: if n == 0 then { inherit list; } else down (n - 1) ([ (n * 10) ] ++ list);
in
[
  (sum 30)
  (1 + sum 30)
  (1 + (2 + sum 30))
  (1 + (2 + (3 + sum 30)))
  (1 + (2 + (3 + (4 + sum 30))))
  (1 + (2 + (3 + (4 + (5 + sum 30)))))
  (between 9 1)
  ([ "a" ] ++ between 9 1)
  ([ "a" ] ++ ([ "b" ] ++ between 9 1))
  ([ "a" ] ++ ([ "b" ] ++ ([ "c" ] ++ between 9 1)))
  ([ "a" ] ++ ([ "b" ] ++ ([ "c" ] ++ ([ "d" ] ++ between 9 1))))
  ([ "a" ] ++ ([ "b" ] ++ ([ "c" ] ++ ([ "d" ] ++ ([ "e" ] ++ between 9 1)))))
  (down 9 [ ]).list
]
