# --strict | unions of empty sets that each have their own object, after a union of other sets
let
  update = a: b: a // b;
  none = removeAttrs { x = 1; } [ "x" ];
  other = removeAttrs { y = 1; } [ "y" ];
  first = update { a = 1; } { b = 2; };
in
builtins.seq first [ (update none none) (update none other) (update first none) (update none first) (builtins.attrNames (update other other)) ((update none other) ? a) ]
