# --strict | readDir, readFileType, pathExists, readFile
[ (builtins.readDir ./tree) (builtins.readFileType ./tree/link) (builtins.pathExists ./tree/nope) (builtins.pathExists "${toString ./tree}/B/") (builtins.pathExists ./tree/link) (builtins.readFile ./tree/a/z) (builtins.hashFile "sha256" ./tree/B) (builtins.pathExists "${toString ./tree}/a/.") ]
