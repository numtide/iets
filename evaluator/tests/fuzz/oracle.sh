#!/usr/bin/env bash
# oracle.sh OUT    builds oracle.cc with the libraries of Nix 2.36.0
set -euo pipefail
here=$(dirname "$0")
# The development files that belong to the program NIX_ORACLE.
expr=/nix/store/g41n5m87p3xsc4m79lv8j9ra2zsw7x1k-nix-expr-2.36.0-dev
flake=/nix/store/b1s1p2b5bcy228d2bwgkj70ilcyrslv1-nix-flake-2.36.0-dev
pc() { sed -n "s/^$1: //p" "$2"; }
includes=() libraries=()
add() {
  local input
  [[ " ${seen:-} " != *" $1 "* ]] || return 0
  seen="${seen:-} $1"
  [ ! -d "$1/include" ] || includes+=(-isystem "$1/include")
  [ ! -d "$1/lib" ] || libraries+=(-L"$1/lib" -Wl,-rpath,"$1/lib")
  [ -f "$1/nix-support/propagated-build-inputs" ] || return 0
  for input in $(cat "$1/nix-support/propagated-build-inputs"); do add "$input"; done
}
add "$expr"
add "$flake"
CXX=${CXX:-/nix/store/ii6p6kc1brz3vycqg88q4zb4xd2dmqwp-gcc-wrapper-16.2.0/bin/g++}
"$CXX" -std=c++23 -O1 "${includes[@]}" "$here/oracle.cc" -o "$1" "${libraries[@]}" \
  -lnixflake -lnixexpr -lnixfetchers -lnixstore -lnixutil -lgc
