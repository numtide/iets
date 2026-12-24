#!/usr/bin/env bash
# build.sh LIBRARY OUT    makes the program OUT from host.cc. LIBRARY is libnixcore.a of rustc, or embed.so of tools/build.sh.
set -eu
. "$(dirname "$0")/../lib.sh"
library=$(readlink -f "$1") program=$(realpath -m "$2")
export header=$tests/../crates/embed source=$tests/host/host.cc library program
NIX_BUILD_SHELL=$(type -P bash) "$(dirname "$NIX_ORACLE")/nix-shell" "$tests/host/shell.nix" --argstr nixpkgs "$(nixpkgs_path)" --run '
  packages="nix-flake nix-expr nix-store nix-main nix-cmd nix-util"
  c++ -std=c++23 -O1 -w -I"$header" $(pkg-config --cflags $packages) "$source" -o "$program" \
    "$library" -Wl,-rpath,"$(dirname "$library")" $(pkg-config --libs $packages) -lgc -lpthread -ldl -lm'
