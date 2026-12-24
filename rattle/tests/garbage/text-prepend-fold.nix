# foldl' that puts each item before the text
# memory 22
builtins.hashString "sha256" (builtins.foldl' (text: i: toString i + "," + text) "" (builtins.genList (i: i) 40000))
