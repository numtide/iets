# --strict | strings are bytes: length of a multi-byte character; toJSON of a cut character fails
[ (builtins.stringLength "é") (builtins.toJSON "é\u0001\n") (builtins.toJSON "a/b<>&\t") ]
