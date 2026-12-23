#!/usr/bin/env bash
# workloads.sh BIN [NAME..]           compares ../../bench/workloads with the results of Nix in workloads/results
# workloads.sh record NIX [NAME..]    makes that file again
# A line of the file: NAME, the value or its SHA-256, and the SHA-256 of the warnings if there are any.
# STATES=FILE gets a line "STATE workloads/NAME" for each workload.
set -u
. "$(dirname "$0")/lib.sh"
clean_env
results=$tests/workloads/results
cd "$tests/../../bench/workloads"
NIXPKGS=$(nixpkgs_path)
export NIXPKGS NIX_PATH=nixpkgs=$NIXPKGS NIX_REMOTE=dummy://
all=(nixpkgs-hello nixos-minimal nixos-server nixos-plasma nixpkgs-intersect-lists synthetic/{attrs,calls,derivations,fixed-derivations,producer-inputs,strings})

short() { if [ "$(wc -c <"$1")" -gt 200 ]; then sha256sum <"$1" | cut -d' ' -f1; else cat "$1"; fi; }

# result BIN NAME DIR/PREFIX
result() {
  nice -n 15 timeout -s KILL $((120 * SLOWER)) "$1" --eval --readonly-mode --strict --json "$2.nix" >"$3.all" 2>"$3.err"
  echo $? >"$3.code"
  short "$3.all" >"$3.out"
}

check() {
  local dir state
  dir=$(scratch)
  read -r _ want warnings <<<"$(grep "^$1 " "$results")"
  echo 0 >"$dir/want.code"
  echo "$want" >"$dir/want.out"
  NIXEVAL_COUNTS=$dir/got.counts result "$bin" "$1" "$dir/got"
  mv "$dir/got.err" "$dir/errors"
  if [ -s "$dir/errors" ]; then sha256sum <"$dir/errors" | cut -d' ' -f1; fi >"$dir/got.err"
  if [ -n "$warnings" ]; then echo "$warnings"; fi >"$dir/want.err"
  state=$(state "$dir")
  echo "$state workloads/$1" >>"$STATES"
  [ "$state" = ok ] || { echo "--- $state $1"; differences "$dir"; head -5 "$dir/errors"; }
}

if [ "$1" = record ]; then
  nix=$2; shift 2
  [ $# = 0 ] && set -- "${all[@]}"
  for name; do
    result "$nix" "$name" "$SCRATCH/nix"
    [ "$(cat "$SCRATCH/nix.code")" = 0 ] || { cat "$SCRATCH/nix.err"; exit 1; }
    echo "$name $(cat "$SCRATCH/nix.out") $([ ! -s "$SCRATCH/nix.err" ] || sha256sum <"$SCRATCH/nix.err" | cut -d' ' -f1)" | sed 's/ *$//'
  done >"$SCRATCH/new"
  { grep -vFf <(printf '%s \n' "$@") "$results"; cat "$SCRATCH/new"; } 2>/dev/null | sort -o "$results"
  exit
fi
bin=$(full_path "$1"); shift
[ $# = 0 ] && set -- "${all[@]}"
export STATES=${STATES:-$SCRATCH/states} bin results
: >"$STATES"
export -f result check short scratch state starts_again differences last_error
printf '%s\n' "$@" | xargs -P "$JOBS" -I{} bash -c 'check "$1"' - {}
verdict workloads $#
