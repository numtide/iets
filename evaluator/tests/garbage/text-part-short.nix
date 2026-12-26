# Many different short parts of texts, which can be names.
let
  parts =
    i:
    let
      text = builtins.hashString "sha512" (toString i);
    in
    builtins.genList (j: builtins.substring (j * 8) 24 text) 13;
in
builtins.foldl' (a: i: a + builtins.length (builtins.filter (x: x == "zz") (parts i))) 0 (builtins.genList (i: i) 600000)
