# --strict | let, in, with, assert as part of a path, a URL or a search path are not keywords (values longer than 48 bytes)
let s = {
  a = baseNameOf ./x+let                                                             ;
  b = baseNameOf ./0001-let.patch                                                    ;
  c = http://example.org/?let=1                                                      ;
  d = let y = baseNameOf ./1-in; z = 5; in [ y z ]                                                    ;
  e = let p = a: <let/x>; in 1                                                           ;
  f = baseNameOf ./9-with                                                            ;
  g = http://example.org/a+assert                                                    ;
  h = { let-x = 1; in' = 2; }.let-x                                                    ;
  i = 1;
}; in s
