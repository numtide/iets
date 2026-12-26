# --strict | fromJSON with a NUL character
builtins.fromJSON "\"a\\u0000b\""
