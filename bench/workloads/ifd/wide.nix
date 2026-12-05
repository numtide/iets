# Independent imports in a list: every one is found by one walk.
{ nonce, bash, coreutils, sleep ? "0.2", n ? "100" }:
let
  lib = import ./lib.nix { inherit nonce bash coreutils sleep; };
  count = builtins.fromJSON n;
in
builtins.genList (i: lib.ifd "wide-${toString i}" i) count
