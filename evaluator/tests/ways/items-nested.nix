# --json --strict | names and values that JSON writes in a special way
{ b = { outPath = "/x"; }; a = [ 1 { __toString = s: "q"; } ]; c = { d = { e = null; f = 1.5; }; }; z = { }; "a b\"" = "ü"; }
