#!/usr/bin/env bash
# hosts.sh BIN [NUMBER..]    compares the systems of private flakes with Nix: the path of the system and all warnings
# TARGETS=FOLDER (default $RATTLE_HOME/targets) has hosts.list with lines "nixos|darwin FLAKE NAME", the flakes src-FLAKE, and the
# results of Nix ref/FLAKE.NAME.drv and ref/FLAKE.NAME.err. Without it, the status is 2.
#
# Some inputs are Git repositories that Nix has fetched before: they come from the cache of the user, and nothing else does.
#
# The report has only numbers of lines of that list: the names are private. OUTPUT=FOLDER keeps the output of each host.
# TIMES=1 also prints the wall time and the peak memory of each host. JOBS=4 hosts run at the same time.
set -u
. "$(dirname "$0")/lib.sh"
export GIT_CACHE=${GIT_CACHE:-$HOME/.cache/nix/gitv3}
clean_env
TARGETS=${TARGETS:-$RATTLE_HOME/targets}
export NIXEVAL_SOURCES=${NIXEVAL_SOURCES:-$TARGETS/sources} TARGETS
export STATES=${STATES:-$SCRATCH/states}
[ -s "$TARGETS/hosts.list" ] || { echo "hosts: there is no $TARGETS/hosts.list"; exit 2; }
bin=$(full_path "$1"); shift
export OUTPUT=${OUTPUT:-$(scratch)}

host() {
  local bin=$1 number=$2 kind flake name dir start
  read -r kind flake name < <(sed -n "${number}p" "$TARGETS/hosts.list")
  dir=$OUTPUT/$number
  rm -rf "$dir"
  mkdir -p "$dir/cache/nix"
  ln -s "$GIT_CACHE" "$dir/cache/nix/gitv3"
  cp "$TARGETS/ref/$flake.$name.drv" "$dir/want.out" && echo 0 >"$dir/want.code"
  # Nix also tells what it fetches.
  warnings "$TARGETS/ref/$flake.$name.err" >"$dir/want.err"
  ulimit -c 0
  start=${EPOCHREALTIME/./}
  NIXEVAL_COUNTS=$dir/got.counts XDG_CACHE_HOME=$dir/cache timeout -s KILL "${LIMIT:-300}" "$bin" eval --raw \
    "path:$TARGETS/src-$flake#${kind}Configurations.\"$name\".config.system.build.toplevel.drvPath" >"$dir/got.out" 2>"$dir/all.err"
  echo $? >"$dir/got.code"
  warnings "$dir/all.err" >"$dir/got.err"
  [ -z "${TIMES:-}" ] || echo "$number $(((${EPOCHREALTIME/./} - start) / 1000)) ms" >&2
  echo "$(state "$dir") hosts/$number"
}
# The first lines of the texts that a program can print
warnings() { grep -aE '^(evaluation warning|trace):' "$1"; }
export -f host warnings state starts_again last_error

numbers=("$@")
[ $# -gt 0 ] || mapfile -t numbers < <(seq "$(wc -l <"$TARGETS/hosts.list")")
printf '%s\n' "${numbers[@]}" | xargs -P "${JOBS_HOSTS:-4}" -I{} bash -c 'host "$1" {}' - "$bin" | sort -V -k2 >"$STATES"
grep -v '^ok ' "$STATES"
verdict hosts ${#numbers[@]}
