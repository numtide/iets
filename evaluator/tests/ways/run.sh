#!/usr/bin/env bash
# run.sh check BIN [NAME..]     runs each program NAME.nix in each way of the file `ways`, and compares all output with Nix
# run.sh record NIX [NAME..]    makes NAME.exp from Nix
# WAYS=FILE is another file of ways. SLOW=1 adds the programs that need more than a few seconds.
# STATES=FILE gets a line "STATE ways/WAY/NAME" for each run. These states come after those of the other suites:
#   again    all output is right, but the evaluator started from the beginning to get it
#   memory   all output is right, but it needs more memory than the program allows
#   idle     all output is right, but the program has to use its helper threads and did not
#   unused   the settings of the way have no effect
#
# Line 1 of a program is "# <flags for nix-instantiate> | <what it proves>". After it can come:
#   # slow            leave it out without SLOW=1
#   # memory race 2000    the limit for `memory` in the way `race`, in MB. ThreadSanitizer needs more, so there is no limit then
#   # parallel        the state `idle` is possible
#   # fails           Nix gives an error. A program without this line that ends with an error compares nothing: its state is `test`
#   # again WHY       it may start again, because of WHY
#   # one-pass        it may not evaluate again what failed: no error is new
#   # often           it also runs in the ways with `only=often`: with so many collections, others need too much time
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
cd "$tests/ways"
clean_env
needs NIXPKGS
export NIX_REMOTE=dummy:// NIX_PATH=nixpkgs=$NIXPKGS
ways=${WAYS:-$tests/ways/ways}

directive() { sed -n "/^#/!q; s/^# $2 *//p" "$1.nix"; }
has() { sed '/^#/!q' "$1.nix" | grep -q "^# $2\b"; }

# result NAME SETTING..
result() {
  local name=$1 flags; shift
  flags=$(head -1 "$name.nix" | sed 's/^# *//; s/|.*//')
  recorded timeout -s KILL $((${LIMIT:-60} * SLOWER)) env "$@" "$bin" --eval --readonly-mode $flags "./$name.nix"
}

# with_peak FILE NAME SETTING..    also writes the peak of the memory in KiB
with_peak() {
  local file=$1; shift
  local program=$bin bin=$SCRATCH/with-peak.$BASHPID
  printf '#!/bin/sh\nexec %q -q -o %q -f %%M %q "$@"\n' "$(type -P time)" "$file" "$program" >"$bin"
  chmod +x "$bin"
  result "$@"
}

summary_of_counts() { [ ! -e "$1" ] || awk '!/^#/ {sum[$1] += $2; if ($2 !~ /^[0-9]/) sum[$1] = $2} END {for (key in sum) printf "%s %s  ", key, sum[key]}' "$1"; }

check() {
  local dir=$1 way=$2 name=$3 state limit; shift 3
  rm -f "$dir"/*
  NIXEVAL_COUNTS=$dir/counts with_peak "$dir/peak" "$name" "$@" >"$dir/got"
  unpack "$dir/got" "$dir/got"
  unpack "$name.exp" "$dir/want"
  state=$(state "$dir")
  if has "$name" fails; then [ "$(cat "$dir/want.code")" != 0 ]; else [ "$(cat "$dir/want.code")" = 0 ]; fi || state=test
  [ ! -e "$dir/counts" ] || cat "$dir/counts" >>"$SCRATCH/counts.$way"
  if [ "$state" = ok ] && [ "$way" != plain ]; then
    limit=$(directive "$name" "memory $way")
    if grep -qs '^again ' "$dir/counts" && [ "$(sed -n 's/^again //p' "$dir/counts" | sort -u)" != "$(directive "$name" again)" ]; then
      state=again
    elif has "$name" one-pass && grep -qs '^# second pass' "$dir/counts"; then
      state=again
    elif [ -n "$limit" ] && [ -z "${TSAN_OPTIONS:-}" ] && [ "$(cat "$dir/peak")" -gt $((limit * 1000)) ]; then
      state=memory
    elif has "$name" parallel && [[ $way = @(threads|race)* ]] && [ "$(count tasks "$dir/counts")" -lt 100 ]; then
      state=idle
    fi
  fi
  echo "$state ways/$way/$name" >>"$STATES"
  [ "$state" != ok ] || return
  echo "--- $state $way/$name: $(head -1 "$name.nix" | sed 's/.*| *//')"
  differences "$dir"
  echo "peak of the memory: $(cat "$dir/peak") KiB. $(summary_of_counts "$dir/counts")"
}

if [ "$mode" = batch ]; then
  report=$(check "$(scratch)" "$@")
  # Other runs print at the same time.
  [ -z "$report" ] || echo "$report"
  exit
fi
[ $# != 0 ] || set -- $(ls -- *.nix | sed 's/\.nix$//')
if [ "$mode" = record ]; then
  for name; do LIMIT=300 result "$name" >"$name.exp"; done
  echo "recorded $#"
  exit
fi

names=()
for name; do [ -z "${SLOW:-}" ] && has "$name" slow || names+=("$name"); done
export STATES=${STATES:-$SCRATCH/states}
: >"$STATES"
runs=0
# `gate.sh` runs this script several times in one folder.
rm -f "$SCRATCH"/counts.*
while read -r way settings; do
  need=$(grep -o '[a-z]*>[0-9]*' <<<"$settings")
  only=$(sed -n 's/.* only=\([a-z]*\).*/\1/p' <<<"$settings")
  settings=$(sed 's/ *[a-z]*>[0-9]*//; s/ *only=[a-z]*//' <<<"$settings")
  some=()
  for name in "${names[@]}"; do [ -n "$only" ] && ! has "$name" "$only" || some+=("$name"); done
  [ ${#some[@]} != 0 ] || continue
  for name in "${some[@]}"; do echo "$way $name $settings"; done | sed 's/ *$//' | xargs -P "${JOBS_WAYS:-3}" -L 1 "$tests/ways/run.sh" batch "$bin"
  runs=$((runs + ${#some[@]}))
  if [ -n "$need" ]; then
    found=$(count "${need%>*}" "$SCRATCH/counts.$way")
    runs=$((runs + 1))
    if [ "$found" -gt "${need#*>}" ]; then echo "ok ways/$way"; else echo "unused ways/$way"; fi >>"$STATES"
    echo "$way: ${need%>*} $found"
  fi
done < <(grep -v '^#' "$ways")
verdict ways "$runs"
