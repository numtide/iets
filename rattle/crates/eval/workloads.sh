#!/usr/bin/env bash
# workloads.sh BIN [WORKLOAD]...   checks the results of ../../../bench/workloads and counts instructions
# The count is for `--check off`, so it does not have the work of the helper threads.
# NIXPKGS: the source tree, the one that the results below belong to. PERF: the program, or nothing for no counts.
set -euo pipefail
cd "$(dirname "$0")"
bin=$1
shift
data=${RATTLE_HOME:-$HOME/tmp/rattle}/base
export NIXPKGS=${NIXPKGS:-$(cat "$data/nixpkgs-path")}
export NIX_PATH=nixpkgs=$NIXPKGS
perf=${PERF-$(cat "$data/perf-path")}
# With stand-in hashes. The team that makes the hashes real puts the paths of Nix here.
declare -A results=(
  [nixpkgs-hello]=hclbh1mq50c14hp09sdkv59yqgjwzdjj-hello-2.12.3
  [nixos-minimal]=bxcrz03z6b4dsd0dy37s0k4qcsjsdcdc-nixos-system-minimal-27.05pre-git
  [nixos-server]=455308x0niig8ys1md0k3qwnfdn1hd5l-nixos-system-server-27.05pre-git
  [nixos-plasma]=3flkdh5f5sffwn8lk27l50cn0fjaz9w9-nixos-system-plasma-27.05pre-git
)
[ $# = 0 ] && set -- nixpkgs-hello nixos-minimal nixos-server nixos-plasma
counts=$(mktemp)
trap 'rm -f "$counts"' EXIT
code=0
for name; do
  got=$("$bin" --eval "../../../bench/workloads/$name.nix") || true
  [ -z "$perf" ] || "$perf" stat -x, -e instructions:u -o "$counts" -- \
    "$bin" --check off --eval "../../../bench/workloads/$name.nix" > /dev/null
  state=same
  [ "$got" = "\"/nix/store/${results[$name]}.drv\"" ] || { state="DIFFERENT $got"; code=1; }
  printf '%-14s %8s M  %s\n' "$name" "$(awk -F, '/instructions/ {printf "%.0f", $1 / 1e6}' "$counts")" "$state"
done
exit $code
