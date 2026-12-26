# --strict | the program of an expression with very many parts needs no time that grows with their square
builtins.match (builtins.concatStringsSep "" (builtins.genList (i: "a*") 45000)) "b"
