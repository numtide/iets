#!/usr/bin/env bash
# lang.sh BIN nix|iets [NAME..]   the language tests of Nix 2.36.0, or those of iets in ../../tests/lang
# BIN has the interface of nix-instantiate. The first suite has recorded output. For the second one, this script runs Nix once
# and keeps the results in $REFS, by a hash of the tests.
# STATES=FILE gets a line "STATE SUITE/NAME" for each case. docs/testing.md explains the states.
# SHOW=1 prints the difference of each case that is not ok.
set -u
. "$(dirname "$0")/lib.sh"
bin=$(full_path "$1"); suite=$2; shift 2
clean_env
unset NIX_PATH
# As common/init.sh in the test suite of Nix.
export TEST_VAR=foo NIX_REMOTE=dummy:// NIX_STORE_DIR=/nix/store NIX_CONF_DIR=$tests/conf
case $suite in
  nix | nix-batch) cd "$NIX_SRC/tests/functional" ;;
  iets | iets-batch) cd "$tests/../../tests" ;;
esac
# A result can have the hash of a path, so the folder is a part of the key.
[ "$suite" != iets ] || needs REFS
[ "$suite" != iets ] || export RESULTS=$REFS/lang-iets-$({ echo "$PWD $NIX_ORACLE"; find lang -type f -print0 | sort -z | xargs -0 sha256sum; } | sha256sum | cut -c1-32)

# The name of the program is in the text about a wrong command line.
instantiate() { (exec -a nix-instantiate "$program" ${STORE_MODE:-} "$@"); }

# flags_of NAME DEFAULT
flags_of() {
  if [ -e "lang/$1.flags" ]; then sed 's/#.*//' "lang/$1.flags"; else echo "$2"; fi
  # iets has this hash without a feature.
  [ "$1" = eval-okay-hash-blake3 ] && echo --extra-experimental-features blake3-hashes
}

# run NAME PROGRAM    as lang.sh in the test suite of Nix
run() {
  local name=$1 program=$2 flags
  case $name in
    parse-*) instantiate --parse - <"lang/$name.nix" ;;
    eval-fail-*)
      flags=$(flags_of "$name" "--eval --strict --show-trace")
      [[ $flags = *--eval* ]] || flags="--eval --strict $flags"
      instantiate $flags "lang/$name.nix" ;;
    *)
      if [ -e "lang/$name.exp.xml" ]; then instantiate --eval --xml --no-location --strict "lang/$name.nix"; else
        NIX_PATH=lang/dir3:lang/dir4 HOME=/fake-home instantiate $(flags_of "$name" "") --eval --strict "lang/$name.nix"
      fi ;;
  esac
}

# limited SECONDS NAME PROGRAM    Nix looks at a signal only between two steps, so it needs a hard end. TERM would end only
# the shell, and `-k` does nothing after that: Nix would run without an end.
limited() { timeout -s KILL $(($1 * SLOWER)) bash -c 'run "$1" "$2"' - "$2" "$3"; }
export -f instantiate flags_of run

normal() { sed "s!$PWD!/pwd!g" "$1" | tr -d '\0'; }

# The number of a line changes with each edit of derivation.nix.
postprocess() { if [ -e "lang/$1.postprocess" ]; then bash "lang/$1.postprocess" "$2" 2>/dev/null; fi; }

# These two write DIR/want.code, DIR/want.out and DIR/want.err.
want_recorded() {
  local base=lang/$1 dir=$2 file
  case $1 in *-fail-*) echo 1 ;; *) echo 0 ;; esac >"$dir/want.code"
  # A file that is missing stands for no output.
  : >"$dir/want.out"
  : >"$dir/want.err"
  for file in "$base".exp{,.xml}; do [ ! -e "$file" ] || normal "$file" >"$dir/want.out"; done
  [ ! -e "$base.err.exp" ] || normal "$base.err.exp" >"$dir/want.err"
}

# Without want.code, Nix did not end. want.mode has the flags for our program.
want_from_nix() {
  local kept=$RESULTS/$1
  if [ ! -d "$kept" ]; then
    mkdir -p "$RESULTS"
    ask_nix "$1" "$2"
    # Another run can do the same at the same time.
    mkdir "$kept.$$" && cp "$2"/want.* "$kept.$$" && mv -T "$kept.$$" "$kept" 2>/dev/null || rm -rf "$kept.$$"
  fi
  cp "$kept"/want.* "$2"
  # Such a case also reads the store of the machine, and that can have other objects now.
  [ ! -s "$2/want.mode" ] || { rm "$2"/want.*; ask_nix "$1" "$2"; }
}

ask_nix() {
  # The folder of the user is no real one.
  local -x XDG_CACHE_HOME=$2/cache
  local name=$1 dir=$2 code
  : >"$dir/want.mode"
  limited 20 "$name" "$NIX_ORACLE" >"$dir/raw.out" 2>"$dir/raw.err"; code=$?
  if [ $code = 1 ] && [[ $name = eval-okay-* ]]; then
    # Some cases read a store path that they made. Then both programs get this flag.
    echo --read-write-mode >"$dir/want.mode"
    NIX_REMOTE=$dir/store STORE_MODE=--read-write-mode limited 20 "$name" "$NIX_ORACLE" >"$dir/raw.out" 2>"$dir/raw.err"; code=$?
    chmod -R u+w "$dir/store"; rm -rf "$dir/store"
  fi
  [ $code -lt 124 ] || return
  echo $code >"$dir/want.code"
  normal "$dir/raw.out" >"$dir/want.out"
  normal "$dir/raw.err" >"$dir/want.err"
}

batch() {
  local dir name state
  dir=$(scratch)
  for name; do
    rm -f "$dir"/want.*
    if [ "$suite" = nix ]; then want_recorded "$name" "$dir"; else want_from_nix "$name" "$dir"; fi
    NIXEVAL_COUNTS=$dir/got.counts STORE_MODE=$(cat "$dir/want.mode" 2>/dev/null) limited 10 "$name" "$bin" >"$dir/raw.out" 2>"$dir/raw.err"
    echo $? >"$dir/got.code"
    normal "$dir/raw.out" >"$dir/got.out"
    normal "$dir/raw.err" >"$dir/got.err"
    postprocess "$name" "$dir/got"
    state=$(state "$dir")
    echo "$state $suite/$name" >>"$STATES"
    if [ "$state" != ok ] && [ -n "${SHOW:-}" ]; then
      echo "--- $state $suite/$name"
      differences "$dir"
    fi >>"$dir/report"
  done
  [ ! -e "$dir/report" ] || cat "$dir/report"
}

if [[ $suite = *-batch ]]; then suite=${suite%-batch}; batch "$@"; exit; fi

cases() {
  for file in lang/{parse,eval}-{okay,fail}-*.nix; do
    name=$(basename "$file" .nix)
    [ -e "lang/$name.exp-disabled" ] || echo "$name"
  done
}
[ $# = 0 ] && set -- $(cases)
for name; do [ -e "lang/$name.nix" ] || { echo "$suite: there is no test $name"; exit 2; }; done
export STATES=${STATES:-$SCRATCH/states}
: >"$STATES"
split 8 "$@" | xargs -P "$JOBS" -L 1 "$tests/lang.sh" "$bin" "$suite-batch"
verdict "$suite" $#
