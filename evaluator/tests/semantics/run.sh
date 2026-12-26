#!/usr/bin/env bash
# run.sh record|check BIN [NAME..]   BIN = a program with the interface of nix-instantiate
# A case is NAME.nix. Line 1 is "# <flags for nix-instantiate> | <what it proves>". The flag RW means a store that can be written.
# NAME.exp has the complete output of Nix with --show-trace, as `recorded` in ../lib.sh writes it.
# STATES=FILE gets a line "STATE semantics/NAME" for each case.
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
cd "$tests/semantics"
clean_env

result() {
  local case=$1 flags kind=--readonly-mode
  flags=$(head -1 "$case.nix" | sed 's/^# *//; s/|.*//')
  if [[ " $flags" = *" RW "* ]]; then
    flags=${flags/RW /} kind=--read-write-mode
    # Nix records with its real store: the prefix of a store in another folder is in some messages.
    [ "$mode" = record ] || [ "$bin" = "$NIX_ORACLE" ] || flags="--store $(scratch) $flags"
  fi
  recorded timeout -s KILL $((60 * SLOWER)) "$bin" --eval --show-trace $kind $flags "./$case.nix"
}

check() {
  local dir=$1 name=$2 state
  NIXEVAL_COUNTS=$dir/got.counts result "$name" >"$dir/got"
  unpack "$name.exp" "$dir/want"
  unpack "$dir/got" "$dir/got"
  state=$(state "$dir")
  echo "$state semantics/$name" >>"$STATES"
  [ "$state" = ok ] || { echo "--- $state $name: $(head -1 "$name.nix" | sed 's/.*| *//')"; differences "$dir"; }
}

if [ "$mode" = batch ]; then
  dir=$(scratch)
  # Other batches print at the same time.
  report=$(for name; do check "$dir" "$name"; done)
  [ -z "$report" ] || echo "$report"
  exit
fi

[ $# = 0 ] && { set -- *.nix; set -- "${@%.nix}"; }
if [ "$mode" = record ]; then
  for name; do result "$name" >"$name.exp"; done
  echo "recorded $#"
  exit
fi
export STATES=${STATES:-$SCRATCH/states}
: >"$STATES"
split 8 "$@" | xargs -P "$JOBS" -L 1 "$tests/semantics/run.sh" batch "$bin"
verdict semantics $#
