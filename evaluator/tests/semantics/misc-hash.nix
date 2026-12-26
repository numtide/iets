# --strict | hashString, convertHash
let h = builtins.hashString; in [ (h "md5" "") (h "sha1" "a") (h "sha256" "é") (h "sha512" "") (builtins.convertHash { hash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; toHashFormat = "nix32"; }) ]
