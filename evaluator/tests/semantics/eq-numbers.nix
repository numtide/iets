# --strict | integer and float compare by value; large values lose bits; NaN
let nan = builtins.fromJSON "1e308" * 10 - builtins.fromJSON "1e308" * 10; in [ (1 == 1.0) (9007199254740993 == 9007199254740992.0) (9223372036854775807 == 9223372036854775808.0) (nan == nan) ([ nan ] == [ nan ]) (nan < 1) (nan >= 1) (1 >= nan) (0.0 == (0 - 0.0)) ]
