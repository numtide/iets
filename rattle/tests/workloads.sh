#!/usr/bin/env bash
# workloads.sh BIN [NAME..]           compares ../../bench/workloads with the results of Nix in workloads/results
# workloads.sh record NIX [NAME..]    makes that file again
# A long result is in the file as its SHA-256. STATES=FILE gets a line "ok|value|exit workloads/NAME" for each workload.
set -u
. "$(dirname "$0")/lib.sh"
clean_env
results=$tests/workloads/results
cd "$tests/../../bench/workloads"
NIXPKGS=$(nixpkgs_path)
export NIXPKGS NIX_PATH=nixpkgs=$NIXPKGS NIX_REMOTE=dummy://
all=(nixpkgs-hello nixos-minimal nixos-server nixos-plasma nixpkgs-intersect-lists synthetic/{attrs,calls,derivations,fixed-derivations,producer-inputs,strings})

# result BIN NAME
result() {
  local out
  out=$(nice -n 15 timeout 120 "$1" --eval --readonly-mode --strict --json "$2.nix" 2>"$errors/${2//\//-}") || { echo failed; return; }
  if [ ${#out} -gt 200 ]; then sha256sum <<<"$out" | cut -d' ' -f1; else echo "$out"; fi
}

check() {
  local got want state=ok
  got=$(result "$bin" "$1")
  want=$(grep "^$1 " "$results" | cut -d' ' -f2-)
  if [ "$got" = failed ]; then state=exit; elif [ "$got" != "$want" ]; then state=value; fi
  echo "$state workloads/$1" >>"$STATES"
  [ $state = ok ] || printf '%s\n' "--- $state $1" "want $want" "got  $got" "$(grep 'error: .' "$errors/${1//\//-}" | tail -1)"
}

errors=$(mktemp -d)
trap 'rm -rf "$errors"' EXIT
if [ "$1" = record ]; then
  nix=$2; shift 2
  [ $# = 0 ] && set -- "${all[@]}"
  for name; do echo "$name $(result "$nix" "$name")"; done >"$results.new"
  { grep -vFf <(printf '%s \n' "$@") "$results" 2>/dev/null; cat "$results.new"; } | sort -o "$results"
  rm "$results.new"
  exit
fi
bin=$(full_path "$1"); shift
[ $# = 0 ] && set -- "${all[@]}"
export STATES=${STATES:-$(mktemp)} bin results errors
: >"$STATES"
export -f result check
printf '%s\n' "$@" | xargs -P "$JOBS" -I{} bash -c 'check "$1"' - {}
echo "workloads: $# cases, $(summary "$STATES")"
! grep -qv '^ok ' "$STATES"
