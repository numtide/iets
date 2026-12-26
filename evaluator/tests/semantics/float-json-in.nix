# --strict | fromJSON numbers: integer, float, large, negative zero, exponent
map builtins.fromJSON [ "1" "1.0" "-0" "-0.0" "1e3" "9223372036854775807" "-9223372036854775808" "0.1" "1E-2" ]
