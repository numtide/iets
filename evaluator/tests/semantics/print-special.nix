# --strict | print: names that need quotes, escapes in strings, functions, nested empties
{ "a b" = 1; "if" = 2; "or" = 3; "a'b" = 4; "a-b" = 5; "" = 6; "1x" = 7; "é" = 8; "_x" = 9; s = "\n\t\r\"\\\${a} $x \$\${b}"; f = x: x; g = { a, b ? 1 }: a; p = map; q = map 1; r = (a: b: a) 1; e = [ [ ] { } ]; neg = -5; pth = /a/b; }
