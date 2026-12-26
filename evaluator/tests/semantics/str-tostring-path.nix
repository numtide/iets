# --strict | toString of a path does not copy, normal form of paths
[ (toString /a/../b/./c) (/a/b/../c) (toString (/a + "/b/")) ]
