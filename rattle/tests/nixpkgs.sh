#!/usr/bin/env bash
# nixpkgs.sh BIN [SET]           compares every name of nixpkgs, or of a set such as python3Packages, with Nix
# nixpkgs.sh sample BIN          only the names in nixpkgs/sample, against the results in that file
# nixpkgs.sh make-sample         makes that file from the results of Nix
# Each difference is one line: NAME, what Nix has, what BIN has. The results of Nix stay in $REFS and are made once.
#
# A part of nixpkgs that fails is cut in halves until one name is left, so an error of one package hides no other.
# STATES=FILE gets a line "ok|value nixpkgs/NAME" for each name.
# LOOSE=1 leaves out the hash of each path: use it while the store paths are not real.
set -u
. "$(dirname "$0")/lib.sh"
clean_env
export NIX_REMOTE=dummy://
NIXPKGS=$(nixpkgs_path)
REFS=${REFS:-${RATTLE_HOME:-$HOME/tmp/rattle}/refs}
CHUNK=${CHUNK:-128}
sample=$tests/nixpkgs/sample

# range BIN SET FROM COUNT    lines NAME <tab> RESULT
range() {
  local bin=$1 set=$2 from=$3 count=$4 out code err
  err=$work/err.$from
  out=$(part "$bin" "$set" "from = $from; count = $count;" "$err"); code=$?
  if [ $code = 0 ]; then
    jq -r 'to_entries[] | [.key, .value] | @tsv' <<<"$out"
  elif [ "$count" -gt 1 ]; then
    range "$bin" "$set" "$from" $((count / 2))
    range "$bin" "$set" $((from + count / 2)) $((count - count / 2))
  else
    printf '%s\t%s\n' "$(sed -n "$((from + 1))p" "$names")" "$(failure $code "$err")"
  fi
}

# part BIN SET ARGUMENTS ERRORS
part() {
  ulimit -c 0
  nice -n 15 timeout -k 2 300 "$1" --eval --readonly-mode --strict --json \
    -E "import $tests/nixpkgs/chunk.nix { nixpkgs = $NIXPKGS; set = \"$2\"; $3 }" 2>"$4"
}

# failure CODE ERRORS
failure() {
  if [ "$1" -ge 124 ]; then echo "crash $1"; else grep -a "error: ." "$2" | tail -1 | sed "s/^ *//" | tr "\t" " "; fi
}

# all BIN SET    every name, in parallel processes
all() {
  local bin=$1 set=$2 total
  total=$(wc -l <"$names")
  export -f range part failure
  export tests NIXPKGS work names
  seq 0 "$CHUNK" $((total - 1)) | xargs -P "$JOBS" -I{} bash -c 'range "$1" "$2" {} "$3" >"$work/part.{}"' - "$bin" "$set" "$CHUNK"
  cat "$work"/part.* | LC_ALL=C sort
  rm "$work"/part.*
}

names_of() { part "$1" "$2" "count = 0;" "$work/err" | jq -r '.[]'; }

without_hash() { if [ -n "${LOOSE:-}" ]; then sed -E 's|/nix/store/[0-9a-z]{32}-|/nix/store/-|g'; else cat; fi; }

# compare WANT GOT    all lines of files with NAME <tab> RESULT
compare() {
  local bad
  LC_ALL=C join -t$'\t' -a1 -a2 -e '(absent)' -o 0,1.2,2.2 <(without_hash <"$1") <(without_hash <"$2") |
    awk -F'\t' -v states="${STATES:-/dev/null}" '
      {print ($2 == $3 ? "ok" : "value") " nixpkgs/" $1 >states}
      $2 != $3' >"$work/differences"
  cat "$work/differences"
  bad=$(wc -l <"$work/differences")
  echo "nixpkgs: $(wc -l <"$1") names, $bad different"
  [ "$bad" = 0 ]
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
names=$work/names
reference() {
  local set=$1 file
  file=$REFS/$(basename "$NIXPKGS")${set:+-$set}.tsv
  if [ ! -s "$file" ]; then
    mkdir -p "$REFS"
    names_of "$NIX_ORACLE" "$set" >"$names"
    all "$NIX_ORACLE" "$set" >"$file.new" && mv "$file.new" "$file"
  fi
  echo "$file"
}

case $1 in
  make-sample) awk 'NR % 40 == 1' "$(reference "")" >"$sample"; wc -l "$sample" ;;
  sample)
    bin=$(full_path "$2")
    cut -f1 "$sample" >"$names"
    quoted=$(jq -R . "$names" | tr '\n' ' ')
    out=$(part "$bin" "" "picked = [ $quoted ];" "$work/err")
    code=$?
    [ $code = 0 ] || { failure $code "$work/err"; exit 1; }
    jq -r 'to_entries[] | [.key, .value] | @tsv' <<<"$out" >"$work/got"
    compare "$sample" "$work/got" ;;
  *)
    bin=$(full_path "$1"); set=${2:-}
    want=$(reference "$set")
    names_of "$bin" "$set" >"$names"
    all "$bin" "$set" >"$work/got"
    compare "$want" "$work/got" ;;
esac
