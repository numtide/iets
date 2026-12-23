# --strict | replaceStrings: empty pattern, first match wins, replacement is lazy
let r = builtins.replaceStrings; in [ (r [ "" ] [ "-" ] "abc") (r [ "a" "ab" ] [ "1" "2" ] "abab") (r [ "ab" "a" ] [ "1" "2" ] "aba") (r [ "z" ] [ (throw "no") ] "abc") (r [ "" "a" ] [ "X" "Y" ] "aa") (r [ "a" ] [ "" ] "banana") (r [ ] [ ] "x") ]
