# --strict | fromTOML: types, dotted keys, arrays of tables, special floats
builtins.fromTOML "a = 1\nb.c = 1.0\nb.d = \"x\"\n[t]\ne = [1, 2]\nf = {g = true}\n[[q]]\nh = 0xff\n[[q]]\nh = 1_000\ni = '''\nraw\\n'''\nj = inf\n"
