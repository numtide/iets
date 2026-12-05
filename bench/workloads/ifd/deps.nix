# callCabal2nix-like: a derivation whose inputs each come from a generated
# expression.
{ nonce, bash, coreutils, sleep ? "0.2", n ? "100" }:
let
  lib = import ./lib.nix { inherit nonce bash coreutils sleep; };
  count = builtins.fromJSON n;
  pkg = i: import (lib.mk "gen-${toString i}" "echo 'mk: mk \"pkg-${toString i}\" \"echo ${toString i} > \$out\"' > $out") lib.mk;
in
(derivation {
  name = "top";
  system = builtins.currentSystem;
  builder = "/bin/sh";
  deps = builtins.genList pkg count;
}).drvPath
