# --strict | function first, then the set argument, then the body
let t = builtins.trace; in (t "f" ({ a, b ? t "default" 2 }: t "body" (a + b))) (t "arg" { a = t "a" 1; })
