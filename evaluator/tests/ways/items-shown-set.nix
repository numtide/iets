# --json --strict | a trace shows which parts of a set have a value, and an item before the trace gave it one of them
# again order
let
  shared = { a = builtins.length [ 1 2 ]; b = builtins.length [ 1 ]; };
in
[ shared.a (builtins.trace shared 1) shared.b (builtins.trace shared 2) ]
