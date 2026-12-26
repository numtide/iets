# --strict | strings inside a traced value are quoted, a plain string is not
builtins.trace [ "a\"b\n\${x}" ./x { "b c" = 1; "if" = 2; "a'b" = 3; "1a" = 4; } ] 1
