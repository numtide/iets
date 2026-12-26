# --strict | '' directly after a path starts a string (value longer than 48 bytes)
let s = { a = [ ./tree/a''(''                                                          ]; b = 1; }; in [ (builtins.length s.a) s.b ]
