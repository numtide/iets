# comparisons of versions, and the names of packages
# memory 228
let
  inherit (builtins) compareVersions foldl' genList parseDrvName splitVersion length;
  version = i: "${toString (i - i / 7 * 7)}.${toString (i - i / 31 * 31)}.${toString i}-rc${toString (i - i / 3 * 3)}";
  one = sum: i: sum + compareVersions (version i) (version (i + 1)) + length (splitVersion (version i))
    + compareVersions (parseDrvName "some-package-${version i}").version "3.1";
in
foldl' one 0 (genList (i: i) 300000)
