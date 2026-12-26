#!/usr/bin/env bash
# builtins.sh BIN    the cases about builtins in ../crates/eval/src/cases, with traces, against the results of Nix there
# STATES=FILE gets a line "ok|again|bad builtins/FILE" for each file.
set -u
. "$(dirname "$0")/lib.sh"
bin=$(full_path "$1")
clean_env
# The script of the cases writes beside them. front.txt and traces.txt are for unit tests: they have another form.
work=$(scratch)
cp "$tests"/../crates/eval/src/cases/* "$work"
cd "$work"
files=$(grep -l '^> ' *.txt | grep -v '^\(front\|traces\)\.')
export STATES=${STATES:-$SCRATCH/states} bin
: >"$STATES"

check() {
  local report state=bad
  report=$(NIXEVAL_COUNTS=$1.counts ./run.sh check "$bin" "$1")
  if [[ $report = *", all equal" ]]; then state=ok; ! grep -qsE '^again (order|code)' "$1.counts" || state=again; fi
  echo "$state builtins/$1" >>"$STATES"
  [ $state = ok ] || printf '%s\n' "$report" "$(head -"${LINES_MAX:-20}" "$1.diff")"
}
export -f check
xargs -P "$JOBS" -I{} bash -c 'check "$1"' - {} <<<"$files"
verdict builtins $(wc -w <<<"$files")
