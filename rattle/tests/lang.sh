#!/usr/bin/env bash
# lang.sh BIN nix|iets [NAME..]   the language tests of Nix 2.36.0, or those of iets in ../../tests/lang
# BIN has the interface of nix-instantiate. The first suite has recorded output. For the second one, Nix runs beside BIN.
# STATES=FILE gets a line "STATE SUITE/NAME" for each case:
#   ok       all output is the same
#   place    a failure with the right message, but other positions or traces
#   stderr   the right value, but other warnings or traces
#   message  a failure with another message
#   value    another value
#   exit     it fails and must not, or the reverse
#   crash    a signal, a panic or a time limit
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
last_error() { grep -aE '^ *error: .' "$1" | tail -1 | sed 's/^ *//'; }

# The number of a line changes with each edit of derivation.nix.
postprocess() { if [ -e "lang/$1.postprocess" ]; then bash "lang/$1.postprocess" "$2" 2>/dev/null; fi; }

# These write DIR/want.code, DIR/want.out and DIR/want.err. Nobody compares a file that is missing.
want_recorded() {
  local base=lang/$1 dir=$2
  case $1 in *-fail-*) echo 1 ;; *) echo 0 ;; esac >"$dir/want.code"
  if [ -e "$base.exp.xml" ]; then normal "$base.exp.xml" >"$dir/want.out"; return; fi
  [ -e "$base.exp" ] && normal "$base.exp" >"$dir/want.out"
  if [ -e "$base.err.exp" ]; then normal "$base.err.exp"; fi >"$dir/want.err"
}

want_live() {
  # The folder of the user is no real one.
  local -x XDG_CACHE_HOME=$2/cache
  local name=$1 dir=$2 code
  limited 5 "$name" "$NIX_ORACLE" >"$dir/raw.out" 2>"$dir/raw.err"; code=$?
  if [ $code = 1 ] && [[ $name = eval-okay-* ]]; then
    # Some cases read a store path that they made. Then both programs get this flag.
    echo --read-write-mode >"$dir/want.mode"
    NIX_REMOTE=$dir/store STORE_MODE=--read-write-mode limited 5 "$name" "$NIX_ORACLE" >"$dir/raw.out" 2>"$dir/raw.err"; code=$?
    chmod -R u+w "$dir/store"; rm -rf "$dir/store"
  fi
  if [ $code -ge 124 ]; then echo 1 >"$dir/want.code"; return; fi
  echo $code >"$dir/want.code"
  normal "$dir/raw.out" >"$dir/want.out"
  normal "$dir/raw.err" >"$dir/want.err"
}

same() { [ ! -e "$1/want.$2" ] || cmp -s "$1/want.$2" "$1/got.$2"; }

# state DIR CODE
state() {
  local dir=$1 code=$2 want
  want=$(cat "$dir/want.code")
  if [ "$code" -ge 124 ]; then echo crash
  elif [ "$code" != "$want" ]; then echo exit
  elif [ "$want" = 0 ] && ! same "$dir" out; then echo value
  elif same "$dir" err; then echo ok
  elif [ "$want" = 0 ]; then echo stderr
  elif [ "$(last_error "$dir/want.err")" = "$(last_error "$dir/got.err")" ]; then echo place
  else echo message; fi
}

batch() {
  local dir name code state part
  dir=$(mktemp -d)
  for name; do
    rm -f "$dir"/want.*
    if [ "$suite" = nix ]; then want_recorded "$name" "$dir"; else want_live "$name" "$dir"; fi
    STORE_MODE=$(cat "$dir/want.mode" 2>/dev/null) limited 10 "$name" "$bin" >"$dir/raw.out" 2>"$dir/raw.err"; code=$?
    normal "$dir/raw.out" >"$dir/got.out"
    normal "$dir/raw.err" >"$dir/got.err"
    postprocess "$name" "$dir/got"
    state=$(state "$dir" $code)
    echo "$state $suite/$name" >>"$STATES"
    if [ "$state" != ok ] && [ -n "${SHOW:-}" ]; then
      echo "--- $state $suite/$name"
      for part in out err; do
        [ -e "$dir/want.$part" ] && diff "$dir/want.$part" "$dir/got.$part" | head -"${LINES_MAX:-20}"
      done
    fi >>"$dir/report"
  done
  [ -e "$dir/report" ] && cat "$dir/report"
  rm -rf "$dir"
}

if [[ $suite = *-batch ]]; then suite=${suite%-batch}; batch "$@"; exit; fi

cases() {
  for file in lang/{parse,eval}-{okay,fail}-*.nix; do
    name=$(basename "$file" .nix)
    [ -e "lang/$name.exp-disabled" ] || echo "$name"
  done
}
[ $# = 0 ] && set -- $(cases)
export STATES=${STATES:-$(mktemp)}
: >"$STATES"
split 8 "$@" | xargs -P "$JOBS" -L 1 "$tests/lang.sh" "$bin" "$suite-batch"
echo "$suite: $# cases, $(summary "$STATES")"
! grep -qv '^ok ' "$STATES"
