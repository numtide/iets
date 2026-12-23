#!/usr/bin/env bash
# run.sh record|check BIN [NAME..]   BIN = a program with the interface of nix-instantiate
# A case is NAME.nix. Line 1 is "# <flags for nix-instantiate> | <what it proves>".
# NAME.exp holds: exit code, stdout, trace and warning lines, last error message (without position and traces).
# STATES=FILE gets a line "ok|bad semantics/NAME" for each case.
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
cd "$tests/semantics"
clean_env

# The last error is the message itself; Nix prints the traces before it.
result() {
  local case=$1 flags root= mode_flag=--readonly-mode err out code
  flags=$(head -1 "$case.nix" | sed 's/^# *//; s/|.*//')
  err=$(mktemp)
  case " $flags" in *" RW "*)
    flags=${flags/RW /}; root=$(mktemp -d); mode_flag=--read-write-mode
    [ "$mode" = record ] || [ "$bin" = "$NIX_ORACLE" ] && flags="--store $root $flags" ;;
  esac
  out=$(timeout 60 "$bin" --eval $mode_flag $flags "./$case.nix" 2>"$err" | tr -d '\0'; exit "${PIPESTATUS[0]}"); code=$?
  { echo "exit $code"; echo "$out" | sed 's/^/out: /'
    sed 's/\x1b\[[0-9;]*m//g' "$err" | grep -aE '^(evaluation )?(trace|warning):'
    sed 's/\x1b\[[0-9;]*m//g' "$err" | grep -aE '^ *error: .' | tail -1 | sed 's/^ *//; s/^/last /'; } | sed "s|$PWD|DIR|g"
  rm -f "$err"; [ -n "$root" ] && { chmod -R u+w "$root"; rm -rf "$root"; }
}

if [ "$mode" = batch ]; then
  mode=check
  # Other batches print at the same time.
  report=$(for case; do
    if difference=$(diff "$case.exp" <(result "$case")); then echo "ok semantics/$case" >>"$STATES"; else
      echo "bad semantics/$case" >>"$STATES"
      printf '%s\n' "--- $case: $(head -1 "$case.nix" | sed 's/.*| *//')" "$(head -"${LINES_MAX:-12}" <<<"$difference")"
    fi
  done)
  [ -z "$report" ] || echo "$report"
  exit
fi

[ $# = 0 ] && { set -- *.nix; set -- "${@%.nix}"; }
if [ "$mode" = record ]; then
  for case; do result "$case" >"$case.exp"; done
  echo "recorded $#"
  exit
fi
export STATES=${STATES:-$(mktemp)}
: >"$STATES"
split 8 "$@" | xargs -P "$JOBS" -L 1 "$tests/semantics/run.sh" batch "$bin"
bad=$(grep -c ^bad "$STATES")
echo "$# cases, $bad different"
[ "$bad" = 0 ]
