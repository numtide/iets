# --strict | trace prints a value without a force: thunks show as «thunk»
let y = 1 + 1; in builtins.seq y (builtins.trace { a = [ 1 ]; b = { c = 1; }; f = x: x; g = y; h = 1; j = 1 + 1; } (builtins.trace [ (x: x) [ 1 ] y map ] (builtins.trace (x: x) (builtins.trace map (builtins.trace (map 1) (builtins.trace 1.5 (builtins.trace "s\n\"" (builtins.trace null 1))))))))
