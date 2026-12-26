# --strict | sort: calls of the comparator and result with a comparator that is not an order
let t = builtins.trace; in [ (builtins.sort (a: b: t "${toString a}<${toString b}" (a < b)) [ 3 1 2 5 4 ]) (builtins.sort (a: b: true) [ 1 2 3 4 5 6 7 ]) (builtins.sort (a: b: false) [ 3 1 2 ]) (builtins.sort (a: b: a.k < b.k) [ { k = 1; v = 1; } { k = 0; v = 2; } { k = 1; v = 3; } { k = 0; v = 4; } ]) ]
