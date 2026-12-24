# Independent imports that only the demand path reaches, one after the
# other: nothing shows the next one before the last one is read.
{ nonce, bash, coreutils, sleep ? "0.2", n ? "100" }:
let
  lib = import ./lib.nix { inherit nonce bash coreutils sleep; };
  count = builtins.fromJSON n;
in
builtins.foldl' (acc: i: acc + lib.ifd "seq-${toString i}-${toString (acc - acc)}" i) 0 (builtins.genList (i: i) count)
