# Each import needs the value of the one before it.
{ nonce, bash, coreutils, sleep ? "0.2", n ? "100" }:
let
  lib = import ./lib.nix { inherit nonce bash coreutils sleep; };
  count = builtins.fromJSON n;
in
builtins.foldl' (acc: i: lib.ifd "chain-${toString i}" (acc + 1)) 0 (builtins.genList (i: i) count)
