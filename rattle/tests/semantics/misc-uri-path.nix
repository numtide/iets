# --strict | path forms: relative, home excluded, nested interpolation, dots
let x = "b"; in [ (baseNameOf ./a/${x}/c) (./a/${x}.txt == ./a/b.txt) (/a/${x}) (/a/${"b/../c"}) (toString ./.. == toString (./. + "/..")) (a: a/${x}) ]
