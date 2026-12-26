#!/usr/bin/env bash
# workloads.sh BIN [WORKLOAD]...   checks the results of ../../../bench/workloads and counts instructions
# The count is for `--check off` and one thread, so it is nearly the same in each run.
# NIXPKGS: the source tree, the one that the results below belong to. PERF: the program, or nothing for no counts.
set -euo pipefail
cd "$(dirname "$0")"
bin=$1
shift
data=${RATTLE_HOME:-$HOME/tmp/rattle}/base
export NIXPKGS=${NIXPKGS:-$(cat "$data/nixpkgs-path")}
export NIX_PATH=nixpkgs=$NIXPKGS
perf=${PERF-$(cat "$data/perf-path")}
# The paths of Nix 2.36.0. The last two need the position of an attribute, for `modulesLocation` in nixos/lib/eval-config.nix.
declare -A results=(
  [nixpkgs-hello]=rn7g165i9hzzznzrlh53gli2nfzmf97n-hello-2.12.3
  [nixos-minimal]=ryj2gvncm7ny06c1bcdgkw4kysfv8crz-nixos-system-minimal-27.05pre-git
  [nixos-server]=l4f2qhkrm4l4rrivsp5v5gv9pqid9j0a-nixos-system-server-27.05pre-git
  [nixos-plasma]=1826cy7n5lnkcz541wvsm44fghyzlrm1-nixos-system-plasma-27.05pre-git
)
[ $# = 0 ] && set -- nixpkgs-hello nixos-minimal nixos-server nixos-plasma
counts=$(mktemp)
trap 'rm -f "$counts"' EXIT
code=0
for name; do
  got=$("$bin" --eval "../../../bench/workloads/$name.nix") || true
  [ -z "$perf" ] || NIXEVAL_WORKERS=1 "$perf" stat -x, -e instructions:u -o "$counts" -- \
    "$bin" --check off --eval "../../../bench/workloads/$name.nix" > /dev/null
  state=same
  [ "$got" = "\"/nix/store/${results[$name]}.drv\"" ] || { state="DIFFERENT $got"; code=1; }
  printf '%-14s %8s M  %s\n' "$name" "$(awk -F, '/instructions/ {printf "%.0f", $1 / 1e6}' "$counts")" "$state"
done
exit $code
