# --strict | sort of one element forces it, but does not call the comparator
[ (builtins.sort (a: b: throw "no") [ 1 ]) (builtins.tryEval (builtins.sort (a: b: true) [ (throw "x") ])) ]
