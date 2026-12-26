# Updates of small sets that all have other names.
# memory 400
builtins.foldl' (
  a: i:
  a
  + (
    {
      "u${toString i}" = 1;
      b = 2;
    }
    // {
      "v${toString i}" = 1;
      c = 2;
    }
  ).c
) 0 (builtins.genList (i: i) 1000000)
