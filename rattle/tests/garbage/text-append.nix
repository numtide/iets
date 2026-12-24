# a long text from many short ones: foldl' with +
# memory 24
builtins.hashString "sha256" (builtins.foldl' (text: i: text + toString i) "" (builtins.genList (i: i) 80000))
