# --strict | 10,001 nested calls fail
let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 10001
