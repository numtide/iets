# --strict | float: print, toString, toJSON, toXML
let l = [ 1.0 0.1 1.5e10 1.0e100 1.0e-7 123456789.0 1234567.0 100000.0 1000000.0 3.14159265358979 (0 - 0.0) (0.0 * -1) .5 1.0e15 1.0e16 1.0e22 2.2250738585072014e-308 1.7976931348623157e308 (1.0 / 3) 2.5e-5 ]; in { print = l; str = map toString l; json = map builtins.toJSON l; xml = map builtins.toXML [ 0.1 1.0e100 ]; }
