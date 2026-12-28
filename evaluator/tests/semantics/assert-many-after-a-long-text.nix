# RW --strict | many failed assertions with '==' at the end of a file of 32 MiB
let
  double = text: text + text;
  long = builtins.foldl' (text: _: double text) "x" (builtins.genList (i: i) 25);
  file = builtins.toFile "long.nix" "/*${long}*/ x: assert ((x) + 1 == 1); x";
  fails = x: !(builtins.tryEval (import file x)).success;
in
[ (builtins.stringLength long) (builtins.length (builtins.filter fails (builtins.genList (i: i) 100000))) ]
