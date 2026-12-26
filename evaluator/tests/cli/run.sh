#!/usr/bin/env bash
# run.sh record|check BIN [REGEX]   BIN = a program with the interface of nix-instantiate
# Each line of `cases` is a shell command that runs in files/. `nix` is BIN, and `nix_eval` is its form `eval`. `results` has what Nix gives: "$ COMMAND", and
# then the text that `recorded` in ../lib.sh makes.
# STATES=FILE gets a line "STATE cli/COMMAND" for each case. SHOW=1 prints the differences.
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
cd "$tests/cli/files"
clean_env
export NIX_REMOTE=dummy:// HOME=/fake-home XDG_CONFIG_HOME=/var/empty XDG_CONFIG_DIRS=/var/empty NIX_STATE_DIR=/var/empty

nix() { timeout -k 1 $((10 * SLOWER)) bash -c 'exec -a nix-instantiate "$0" "$@"' "$bin" "$@"; }

# `nix eval` of Nix is the same file as nix-instantiate. It copies flakes to a store, so it gets an empty one for this run.
nix_eval() {
  local features=(--extra-experimental-features "flakes nix-command") store errors code
  store=$(scratch) errors=$(mktemp -p "$SCRATCH")
  NIX_REMOTE=$store timeout -k 1 $((30 * SLOWER)) bash -c 'exec -a nix "$0" "$@"' "$bin" eval "${features[@]}" "$@" 2>"$errors"; code=$?
  # Nix shows where the files of the store are.
  sed "s!$store/nix/store!/nix/store!g" "$errors" >&2
  return $code
}

# A case that goes to another folder does not change the next one.
case_of() { (eval "$1"); }

check() {
  local dir=$1 name=$2 state
  NIX_CASE=$name awk 'index($0, "$ ") == 1 {on = $0 == "$ " ENVIRON["NIX_CASE"]} on' "$tests/cli/results" >"$dir/want"
  NIXEVAL_COUNTS=$dir/got.counts recorded case_of "$name" >"$dir/got"
  unpack "$dir/want" "$dir/want"
  unpack "$dir/got" "$dir/got"
  state=$(state "$dir")
  echo "$state cli/$name" >>"$STATES"
  [ "$state" = ok ] || [ -z "${SHOW:-}" ] || { echo "--- $state $name"; differences "$dir"; }
}

if [ "$mode" = batch ]; then
  dir=$(scratch)
  # Other batches print at the same time.
  report=$(for number; do check "$dir" "$(sed -n "${number}p" ../cases)"; done)
  [ -z "$report" ] || echo "$report"
  exit
fi
numbers=$(grep -nE -e "${1:-.}" ../cases | grep -v ':#' | cut -d: -f1)
if [ "$mode" = record ]; then
  while IFS= read -r line; do [[ $line = '#'* ]] || { echo "\$ $line"; recorded case_of "$line"; }; done <../cases >../results
  exit
fi
export STATES=${STATES:-$SCRATCH/states}
: >"$STATES"
split 8 $numbers | xargs -P "$JOBS" -L 1 "$tests/cli/run.sh" batch "$bin"
verdict cli $(wc -w <<<"$numbers")
