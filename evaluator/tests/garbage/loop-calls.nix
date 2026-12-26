# a recursion with very many calls
# memory 139
let
  fib = n: if n < 2 then n else fib (n - 1) + fib (n - 2);
in
fib 32
