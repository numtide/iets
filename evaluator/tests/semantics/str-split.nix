# --strict | split and match: groups, empty matches, anchors
let b = builtins; in [ (b.split "(a)b" "abc") (b.split "([ac])" "abc") (b.split "" "ab") (b.split "x*" "axb") (b.match "a(b)?c" "ac") (b.match "[[:space:]]*(.*)" "  x y") (b.match "a" "ab") (b.match "(a|ab)(c|bcd)(d*)" "abcd") (b.match ".*\n.*" "a\nb") (b.split "(^a)" "aa") ]
