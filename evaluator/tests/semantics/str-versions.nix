# --strict | compareVersions, splitVersion, parseDrvName
let b = builtins; in [ (b.compareVersions "1.0" "1.0pre") (b.compareVersions "2.3a" "2.3") (b.compareVersions "1.10" "1.9") (b.compareVersions "" "1") (b.splitVersion "1.2pre3-x") (b.parseDrvName "nix-0.12pre12876") (b.parseDrvName "a-b-1c") (b.parseDrvName "nox") (b.compareVersions "99999999999999999999" "99999999999999999998") ]
