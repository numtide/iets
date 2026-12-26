# --strict | typeOf and is*
let v = [ 1 1.0 "s" true null [ ] { } (x: x) ./x map ]; b = builtins; in [ (map b.typeOf v) (map b.isFunction v) (map b.isAttrs v) (map b.isPath v) (map b.isString v) (map b.isFloat v) (map b.isInt v) (map b.isNull v) (map b.isBool v) ]
