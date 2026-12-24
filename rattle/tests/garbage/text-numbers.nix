# text to numbers and numbers to text
# memory 188
let
  lib = import <nixpkgs/lib>;
  one = i: let
      padded = lib.fixedWidthNumber 8 i;
      hex = lib.toHexString (i * 4093);
    in
    lib.toIntBase10 padded + lib.fromHexString hex + builtins.stringLength (toString (i * 1.5));
in
builtins.foldl' (sum: i: sum + one i) 0 (lib.range 1 100000)
