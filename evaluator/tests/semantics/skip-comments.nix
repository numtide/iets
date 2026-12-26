# --strict | brackets, quotes and ';' in comments and strings (values longer than 48 bytes)
let f = x: x; s = {
  a = f 1 /* " ( '' ; */ + 1                                                         # ' " [ ; ''
    ;
  b = f "x${''y${"z;"}'' /* } */}; \" ${"}"}"                                                         ;
  c = f ''$${ ''${ ''' ''\${ $ ' ;                                                          '';
  d = f "$${ \${ $ ; $"                                                              ;
  e = with { y = 1; }; assert true; let z = with { q = 2; }; q; in y + z                                   ;
  g = if true then let y = 1; in y else let z = 2; in z                                                    ;
  h = a: let inherit (a) y; in assert y == 1; y                                                            ;
  i = /**/ 1 /***/ + /* * / */ 2                                                             ;
}; in s // { h = s.h { y = 1; }; }
