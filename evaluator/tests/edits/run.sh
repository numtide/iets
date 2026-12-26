#!/usr/bin/env bash
# run.sh BIN [REGEX]     runs the programs of `cases` before and after a change of something outside, two times each.
# Nix runs beside BIN. All output has to be the same: a result that an earlier run kept must never be old.
#
# FIRST and NEXT are options for the first run of a case and for the others; @ is the folder of the cache of that case.
# Without them, the evaluator uses its cache as it does for a user: XDG_CACHE_HOME is that folder.
# NEED='kept>10' demands that NIXEVAL_COUNTS shows more than 10 results that came from an earlier run.
# STATES=FILE gets four lines "STATE edits/NAME/RUN" for each case, with RUN = first, first-again, edit, edit-again. The state
# `test` says that the case itself is wrong: Nix gives an error, or the edit changes nothing, and the case does not say so.
#
# The form of a case: "[NAME FLAG..] what it proves", then shell commands that make the first state, "---", and commands that
# change it. Flags: `fails` (Nix gives an error before or after), `same` (the edit does not change the output). They can set:
#   arguments=(..)  format=(..)   for the evaluator. Default: x.nix and --json
#   input=TEXT                    the standard input
#   store=yes                     a store that Nix can write, in a folder of the case
#   together=N                    so many runs at the same time
set -u
. "$(dirname "$0")/../lib.sh"
clean_env
export HOME=/fake-home XDG_CONFIG_HOME=/var/empty XDG_CONFIG_DIRS=/var/empty NIX_STATE_DIR=/var/empty
files=$tests/edits/files

# For the cases with Git.
repository() { git init -q -b main "$1"; }
commit() {
  git -C "$1" add -A
  GIT_AUTHOR_DATE='2026-01-01T00:00:00Z' GIT_COMMITTER_DATE='2026-01-01T00:00:00Z' \
    git -C "$1" -c user.name=a -c user.email=a@example.org commit -q -m test
}
damage() {
  local file size at
  RANDOM=$1
  find "$CACHE" -type f | while read -r file; do
    size=$(stat -c %s "$file")
    for ((i = 0; size > 0 && i < 20; i++)); do
      at=$(((RANDOM * 32768 + RANDOM) % size))
      printf 'X' | dd of="$file" bs=1 seek=$at conv=notrunc status=none
    done
  done
}

# evaluate WHO PROGRAM OPTION..    the text of `recorded`
evaluate() {
  local STORE=$dir/store.$1 mode=--readonly-mode; shift
  export NIX_REMOTE=dummy://
  if [ "$store" = yes ]; then mode=--read-write-mode NIX_REMOTE=$STORE; fi
  local command=(timeout -s KILL $((30 * SLOWER)) "$@" --eval --strict $mode "${format[@]}" "${arguments[@]}")
  # `recorded` gives an empty standard input.
  [ -z "$input" ] || command=(bash -c 'printf "%s" "$0" | "$@"' "$input" "${command[@]}")
  recorded "${command[@]}" | sed "s!$STORE!/the-store!g; s!$dir/w!/work!g"
}

with_nix() { XDG_CACHE_HOME=$dir/cache.nix evaluate nix "$NIX_ORACLE" >"$dir/want"; unpack "$dir/want" "$dir/want"; }

# compare RUN OPTION..
compare() {
  local label=$name/$1 i state; shift
  for ((i = 0; i < together; i++)); do
    (XDG_CACHE_HOME=$CACHE NIXEVAL_COUNTS=$dir/got.counts evaluate bin "$bin" "${@//@/$CACHE}" >"$dir/got$i") &
  done
  wait
  [ ! -e "$dir/got.counts" ] || cat "$dir/got.counts" >>"$dir/counts"
  for ((i = 0; i < together; i++)); do
    unpack "$dir/got$i" "$dir/got"
    state=$(state "$dir")
    [ "$state" = ok ] || break
  done
  echo "$state edits/$label" >>"$STATES"
  [ "$state" = ok ] || { echo "--- $state $label: $what"; differences "$dir"; }
}

# Nix is right, but does the case prove what it says?
examine() {
  local codes problem=
  codes=$(cat "$dir/want.code" "$dir/before.code" | sort -u | tr '\n' ' ')
  if [[ $flags != *fails* && $codes != "0 " ]]; then problem="Nix gives an error"
  elif [[ $flags = *fails* && $codes = "0 " ]]; then problem="Nix gives no error"
  elif [[ $flags != *same* ]] && cmp -s "$dir/want" "$dir/before"; then problem="the edit changes nothing"
  elif [[ $flags = *same* ]] && ! cmp -s "$dir/want" "$dir/before"; then problem="the edit changes the output"; fi
  [ -z "$problem" ] || { echo "test edits/$name" >>"$STATES"; echo "--- test $name: $problem"; tail -3 "$dir/want.err"; }
}

run_case() {
  local name=$1 flags=$2 what=$3 first=$4 edit=$5
  local store=no arguments=(x.nix) format=(--json) input='' together=1 dir CACHE
  dir=$(scratch)
  CACHE=$dir/cache
  mkdir "$dir/w" "$CACHE"
  cd "$dir/w"
  eval "$first"
  with_nix
  compare first ${FIRST:-}
  compare first-again ${NEXT:-}
  cp "$dir/want" "$dir/before"; cp "$dir/want.code" "$dir/before.code"
  eval "$edit"
  with_nix
  examine
  compare edit ${NEXT:-}
  compare edit-again ${NEXT:-}
  [ ! -e "$dir/counts" ] || cat "$dir/counts" >>"$SCRATCH/counts.edits"
}

# The N-th case of the file, as five texts that end with NUL.
read_case() {
  awk -v want="$1" '
    /^\[/ {
      if (++n != want) next
      match($0, /^\[[^]]*\]/)
      name = flags = substr($0, 2, RLENGTH - 2); what = substr($0, RLENGTH + 2)
      sub(/ .*/, "", name); sub(/^[^ ]* */, "", flags)
      next
    }
    n == want && /^---$/ {part = 1; next}
    n == want {text[part + 0] = text[part + 0] $0 "\n"}
    END {printf "%s%c%s%c%s%c%s%c%s%c", name, 0, flags, 0, what, 0, text[0], 0, text[1], 0}
  ' "$tests/edits/cases"
}

bin=$(full_path "$1")
if [ "${2:-}" = batch ]; then
  mapfile -d '' -t parts < <(read_case "$3")
  # Other cases print at the same time.
  report=$(run_case "${parts[@]}" 2>&1)
  [ -z "$report" ] || echo "$report"
  exit
fi
export STATES=${STATES:-$SCRATCH/states}
rm -f "$SCRATCH/counts.edits"
: >"$STATES"
numbers=$(grep '^\[' "$tests/edits/cases" | grep -nE -e "${2:-.}" | cut -d: -f1)
printf '%s\n' $numbers | xargs -P "$JOBS" -I{} "$tests/edits/run.sh" "$bin" batch {}
runs=$((4 * $(wc -w <<<"$numbers")))
if [ -n "${NEED:-}" ]; then
  found=$(count "${NEED%>*}" "$SCRATCH/counts.edits")
  runs=$((runs + 1))
  if [ "$found" -gt "${NEED#*>}" ]; then echo ok edits; else echo unused edits; fi >>"$STATES"
  echo "${NEED%>*}: $found"
fi
verdict edits "$runs"
