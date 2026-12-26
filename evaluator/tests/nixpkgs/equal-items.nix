# A set of equal items that need only a processor, about 2 ms each: as many threads can work as a program has.
{ count }:
let
  text = builtins.concatStringsSep "" (builtins.genList (_: "0123456789abcdef") 65536);
  item = i: i + builtins.stringLength (builtins.hashString "sha512" text);
in
builtins.listToAttrs (builtins.genList (i: { name = toString i; value = item i; }) count)
