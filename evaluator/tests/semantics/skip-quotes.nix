# --strict | '' after a digit, a path or a minus starts a string; after a name it is part of the name (values longer than 48 bytes)
let x'' = 1; s = {
  a = [ 1''(''                                                          ];
  b = map baseNameOf [ ./tree/a ]                                                      ;
  c = [ (if true then 2 else 1 -''(''                                                          ) ];
  d = [ x''                                                          ];
  e = 1;
}; in s
