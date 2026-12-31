# Shared by the test scripts. Source it.
tests=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
NIX_ORACLE=${NIX_ORACLE:-/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate}
NIX_SRC=${NIX_SRC:-/nix/store/9dh9dsi2scbkmjylx00wh93si6jz8jdi-source}
NIX_EVAL_JOBS=${NIX_EVAL_JOBS:-/nix/store/hjjzan43jl01m9x7vcqbnn8g612jlz4s-nix-eval-jobs-2.35.4/bin/nix-eval-jobs}
# Files that are not in the repository. The folder $NIXEVAL_DATA has all of them, and each has a variable of its own, too:
# NIXPKGS, a source tree; PERF, the program; BASELINE, an iets; REFS, results of Nix that take long and are made once; TARGETS, private systems.
# There is no default. A script that needs one of them and has none says "not run", and its status is 3.
if [ -n "${NIXEVAL_DATA:-}" ]; then
  NIXPKGS=${NIXPKGS:-$(cat "$NIXEVAL_DATA/base/nixpkgs-path")}
  PERF=${PERF:-$(cat "$NIXEVAL_DATA/base/perf-path")}
  BASELINE=${BASELINE:-$NIXEVAL_DATA/base/iets-rust-c3427aca}
  REFS=${REFS:-$NIXEVAL_DATA/refs} TARGETS=${TARGETS:-$NIXEVAL_DATA/targets}
fi
export NIXPKGS=${NIXPKGS:-} PERF=${PERF:-} BASELINE=${BASELINE:-} REFS=${REFS:-} TARGETS=${TARGETS:-}
needs() {
  local name
  for name; do [ -n "${!name}" ] || { echo "not run: set $name or NIXEVAL_DATA"; exit 3; }; done
}
JOBS=${JOBS:-6}
# How many times longer a program may run than it needs, for one with a sanitizer.
export SLOWER=${SLOWER:-1}

python_path() { command -v python3 || echo /nix/store/b27pfnr0b9d0xqjfasrh6nr0lwpfp4zl-python3-3.14.10/bin/python3; }

# A folder for all files of a run. The script that starts first makes it and removes it; the scripts that it starts use it, too.
if [ -z "${SCRATCH:-}" ]; then
  SCRATCH=$(mktemp -d)
  export SCRATCH
  trap 'chmod -R u+w "$SCRATCH"; rm -rf "$SCRATCH"' EXIT
fi
trap 'exit 2' TERM
scratch() { mktemp -d -p "$SCRATCH"; }

# No setting of the user may change a result, and no answer that another build has kept in a cache.
# The settings NIXEVAL_* stay: they say how to test.
clean_env() {
  for name in ${!NIX_@} ${!IETS_@}; do
    case $name in NIX_ORACLE | NIX_SRC | NIX_EVAL_JOBS) ;; *) unset "$name" ;; esac
  done
  export NIX_CONF_DIR=/var/empty NIX_USER_CONF_FILES=/dev/null NIX_PATH= NO_COLOR=1 LC_ALL=C XDG_CACHE_HOME=$SCRATCH/cache
}

# full_path BIN    A suite without a program must stop: a case that expects an error could look good.
full_path() {
  local path=$1
  case $1 in /*) ;; */*) path=$PWD/$1 ;; *) path=$(type -P "$1") ;; esac
  if [ ! -x "$path" ]; then echo "there is no program $1" >&2; kill -TERM $$; fi
  echo "$path"
}

# with_options BIN    BIN, or a script that runs it with $OPTIONS in front of the other arguments, but after `eval`
with_options() {
  [ -n "${OPTIONS:-}" ] || { echo "$1"; return; }
  local script
  script=$(mktemp -p "$SCRATCH" with-options.XXXXXX)
  # The program shows its own name in some messages.
  cat >"$script" <<END
#!/usr/bin/env bash
form=()
[ "\${1:-}" != eval ] || { form=(eval); shift; }
exec -a nix-instantiate $(printf %q "$1") "\${form[@]}" $OPTIONS "\$@"
END
  chmod +x "$script"
  echo "$script"
}

# The names at the top of nixpkgs that Nix cannot evaluate, in quotes. `nixpkgs.sh BIN` makes the file.
names_that_fail() { awk -F'\t' '$2 ~ /^error:/ {printf "\"%s\" ", $1}' "$REFS/$(basename "$NIXPKGS").tsv"; }

# split N ITEM...    prints lines of at most N items, for xargs -L 1
split() { local n=$1; shift; printf '%s\n' "$@" | xargs -n "$n"; }

# recorded PROGRAM ARG..    its output as text: "> " a line of stdout, "! " a line of stderr, "= " the exit status.
# A last line without its newline ends with ¬. The name of the working folder becomes /pwd.
recorded() {
  local dir=$SCRATCH/recorded.$BASHPID
  "$@" >"$dir.out" 2>"$dir.err" </dev/null
  echo "= $?" >"$dir.code"
  [ -s "$dir.out" ] && [ "$(tail -c1 "$dir.out" | wc -l)" = 0 ] && echo '¬' >>"$dir.out"
  sed "s!$PWD!/pwd!g; s/^/> /" "$dir.out"
  sed "s!$PWD!/pwd!g; s/^/! /" "$dir.err" | sed '$a\'
  cat "$dir.code"
  rm -f "$dir".{out,err,code}
}

# unpack FILE PREFIX    makes PREFIX.out, PREFIX.err and PREFIX.code from the text of `recorded`
unpack() {
  sed -n 's/^> //p' "$1" >"$2.out"
  sed -n 's/^! //p' "$1" >"$2.err"
  rm -f "$2.code"
  ! grep -aq '^= ' "$1" || sed -n 's/^= //p' "$1" >"$2.code"
}

last_error() { grep -aE '^ *error: .' "$1" | tail -1 | sed 's/^ *//'; }

# starts_again DIR    whether this run evaluated something two times, and Nix gives no error that explains it: an error in a file
# that nobody has read completely needs a new start.
starts_again() {
  local reasons
  reasons=$(sed -n 's/^again //p' "$1/got.counts" 2>/dev/null | sort -u)
  [ -n "$reasons" ] && ! { [ "$reasons" = error ] && grep -aqs 'error:' "$1"/want.{out,err}; }
}

# has_same_lines DIR    whether several threads wrote the lines of Nix to stderr, each as often, in another order. One thread may not.
has_same_lines() {
  grep -qsE '^threads ([2-9]|[1-9][0-9])' "$1/got.counts" && cmp -s <(LC_ALL=C sort "$1/want.err") <(LC_ALL=C sort "$1/got.err")
}

# state DIR    compares DIR/got.{code,out,err} with DIR/want.*. See docs/testing.md for the states. A part of `want` that is missing
# is not compared; without `want.code`, Nix has given no result. DIR/got.counts is the file of NIXEVAL_COUNTS of this run.
state() {
  local dir=$1 want got good=ok other_order=
  ! starts_again "$dir" || good=again
  ! has_same_lines "$dir" || other_order=yes
  rm -f "$dir/got.counts"
  same() { [ ! -e "$dir/want.$1" ] || cmp -s "$dir/want.$1" "$dir/got.$1"; }
  got=$(cat "$dir/got.code")
  if [ "$got" -ge 124 ]; then echo crash; return; fi
  want=$(cat "$dir/want.code" 2>/dev/null) || { echo unknown; return; }
  if [ "$got" != "$want" ]; then echo exit
  elif ! same out; then echo value
  elif same err; then echo $good
  elif [ -n "$other_order" ]; then echo order
  elif [ "$want" = 0 ]; then echo stderr
  elif [ "$(last_error "$dir/want.err")" = "$(last_error "$dir/got.err")" ]; then echo place
  else echo message; fi
}

# differences DIR    for a reader
differences() {
  local part
  for part in code out err; do
    [ ! -e "$1/want.$part" ] || diff "$1/want.$part" "$1/got.$part" | cut -c1-300 | head -"${LINES_MAX:-20}"
  done
}

# count KEY FILE    the sum of the lines "KEY NUMBER" in a file of NIXEVAL_COUNTS
count() { [ ! -e "$2" ] && echo 0 || awk -v key="$1" '$1 == key {sum += $2} END {print sum + 0}' "$2"; }

# summary FILE    how many cases of each state; the first word of a line is the state
summary() { awk '{n[$1]++} END {for (s in n) printf "%s %d  ", s, n[s]; print ""}' "$1"; }

# verdict SUITE COUNT    the last line of a suite, and its exit status: 1 for a difference, 2 if a case has no state.
# Without the second one, a suite that runs nothing is good.
verdict() {
  local found
  found=$(wc -l <"$STATES")
  if [ "$found" != "$2" ] || [ "$found" = 0 ]; then echo "$1: only $found of $2 cases ran"; return 2; fi
  echo "$1: $2 cases, $(summary "$STATES")"
  ! grep -qv '^ok ' "$STATES"
}
