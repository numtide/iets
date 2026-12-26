# --strict | 9,990 nested calls work
let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 9990
