let f = n: if n == 0 then x.a else f (n - 1); x = { a = f 20; }; in x.a
