# --strict | '?' binds stronger than '//'; unary minus, '!', '->' and '++' group as in the grammar
[ (!{ a = 1; } ? b) (false -> false -> false) (-2 * 3) (1 - 2 - 3) ([ 1 ] ++ [ 2 ] ++ [ 3 ] == [ 1 2 3 ]) (true || throw "no" && false) (1 + 2 == 3 && 2 < 3) (-1 + 2) ({ a = 1; } // { a = 2; } // { b = 3; }) ]
