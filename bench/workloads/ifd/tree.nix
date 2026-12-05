# Two levels with a heavy tail: each of `n` imports gives 4 more. Every
# tenth root is slow, and so is one leaf of the root after it, so a result
# that waits for its whole batch waits for a slow build twice.
{ nonce, bash, coreutils, sleep ? "0.2", n ? "40", slow ? "2" }:
let
  lib = import ./lib.nix { inherit nonce bash coreutils sleep; };
  count = builtins.fromJSON n;
in
let
  leaves = i: ''
    lib: builtins.genList (j: import (lib.mkFor (if ${toString i} - ${toString i} / 10 * 10 == 1 && j == 0 then "${slow}" else "${sleep}") "leaf-${toString i}-''${toString j}" "echo ''${toString j} > \$out")) 4
  '';
  root = i: import (lib.mkFor (if i - i / 10 * 10 == 0 then slow else sleep) "root-${toString i}" "echo '${leaves i}' > $out") lib;
in
builtins.genList root count
