#!/usr/bin/env bash
# run.sh record|check BIN [REGEX]   BIN = a program with the interface of nix-instantiate
# Each line of `cases` is a shell command that runs in files/, and `nix` is BIN. `results` has what Nix gives:
#   $ COMMAND     > a line of the output     ! a line of the standard error output     = the exit status
# STATES=FILE gets a line "STATE cli/COMMAND" for each case, with the states of ../lang.sh. SHOW=1 prints the differences.
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
cd "$tests/cli/files"
clean_env
export NIX_REMOTE=dummy:// HOME=/fake-home XDG_CONFIG_HOME=/var/empty XDG_CONFIG_DIRS=/var/empty NIX_STATE_DIR=/var/empty

nix() { timeout -k 1 $((10 * SLOWER)) bash -c 'exec -a nix-instantiate "$0" "$@"' "$bin" "$@"; }

# marked MARK    a line without its newline ends with ¬
marked() { sed "s!$PWD!/pwd!g; s/^/$1 /" | sed -e '$a\' ; }

result() {
  local out err code
  out=$(mktemp) err=$(mktemp)
  eval "$1" >"$out" 2>"$err" </dev/null; code=$?
  [ -s "$out" ] && [ "$(tail -c1 "$out" | wc -l)" = 0 ] && echo '¬' >>"$out"
  echo "\$ $1"
  marked '>' <"$out"; marked '!' <"$err"
  echo "= $code"
  rm -f "$out" "$err"
}

part() { grep -a "^$2" <<<"$1"; }
last_error() { part "$1" '!' | grep -aE '^! *error: .' | tail -1 | sed 's/^! *//'; }

state() {
  local want=$1 got=$2
  if [ "$want" = "$got" ]; then echo ok
  elif [ "$(part "$got" = | cut -c3-)" -ge 124 ]; then echo crash
  elif [ "$(part "$want" =)" != "$(part "$got" =)" ]; then echo exit
  elif [ "$(part "$want" '>')" != "$(part "$got" '>')" ]; then echo value
  elif [ "$(part "$want" =)" = "= 0" ]; then echo stderr
  elif [ "$(last_error "$want")" = "$(last_error "$got")" ]; then echo place
  else echo message; fi
}

check() {
  local want got state
  want=$(NIX_CASE=$1 awk 'index($0, "$ ") == 1 {on = $0 == "$ " ENVIRON["NIX_CASE"]} on' "$tests/cli/results")
  got=$(result "$1")
  state=$(state "$want" "$got")
  echo "$state cli/$1" >>"$STATES"
  [ "$state" = ok ] || [ -z "${SHOW:-}" ] || printf '%s\n' "--- $state $1" "$(diff <(echo "$want") <(echo "$got") | head -"${LINES_MAX:-20}")"
}

if [ "$mode" = batch ]; then
  # Other batches print at the same time.
  report=$(for number; do check "$(sed -n "${number}p" ../cases)"; done)
  [ -z "$report" ] || echo "$report"
  exit
fi
numbers=$(grep -nE -e "${1:-.}" ../cases | grep -v ':#' | cut -d: -f1)
if [ "$mode" = record ]; then
  while IFS= read -r line; do [[ $line = '#'* ]] || result "$line"; done <../cases >../results
  exit
fi
export STATES=${STATES:-$(mktemp)}
: >"$STATES"
split 8 $numbers | xargs -P "$JOBS" -L 1 "$tests/cli/run.sh" batch "$bin"
echo "cli: $(wc -l <"$STATES") cases, $(summary "$STATES")"
! grep -qv '^ok ' "$STATES"
