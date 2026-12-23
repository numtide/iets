# --strict | toString of lists: empty lists give no extra space, nested lists, null, Booleans
map toString [ [ 1 [ ] 2 ] [ [ ] ] [ [ ] [ ] 1 ] [ null true false 1.5 "s" ] [ [ 1 2 ] [ 3 ] ] [ "" "" ] [ 1 [ [ ] ] 2 ] [ 1 null ] null true false 1 1.0 ]
