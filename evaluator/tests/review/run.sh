#!/usr/bin/env bash
# run.sh record|check BIN [REGEX]   the problems that a review of 1bc7b3a6 found. BIN has the interface of nix-instantiate
# Each line of `cases` is a shell command, and `nix` is BIN. It runs in an empty folder; $files is the folder files/.
# `results` has what Nix gives: "$ COMMAND", and then the text that `recorded` in ../lib.sh makes.
# STATES=FILE gets a line "STATE review/COMMAND" for each case. The differences are printed. CASES=caches has other cases.
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
here=$tests/${CASES:-review} label=${CASES:-review}
clean_env
export NIX_REMOTE=dummy:// HOME=/fake-home XDG_CONFIG_HOME=/var/empty XDG_CONFIG_DIRS=/var/empty NIX_STATE_DIR=/var/empty

nix() { timeout -k 1 $((20 * SLOWER)) bash -c 'exec -a nix-instantiate "$0" "$@"' "$bin" "$@"; }

# own_store FILE..    a store in the empty folder with some files of files/, and $store is the start of their paths
own_store() {
  export NIX_STORE_DIR=$PWD/store
  store=$PWD/store/00000000000000000000000000000000-
  mkdir store
  for name; do cp "$files/$name" "$store$name"; chmod 444 "$store$name"; touch -d @1 "$store$name"; done
}

# own_tree    a flake and its Git repository, with a file that is not in it. Nix can add them to its store
own_tree() {
  export NIX_REMOTE='dummy://?read-only=false'
  mkdir tree
  echo '{ outputs = { self }: { value = self; }; }' >tree/flake.nix
  echo 1 >tree/x
  touch -d @1000000000 tree/* tree
  cp -r tree repository
  git -C repository init -q && git -C repository add x
}

result() {
  local folder files; folder=$(mktemp -d "$(cd /tmp && pwd -P)/tmp.XXXXXXXXXX") files=$folder/files   # A column in an error counts the letters of a path.
  mkdir "$folder"/{work,cache}
  cp -r "$here/files" "$folder"
  (cd "$folder/work" && XDG_CACHE_HOME=$folder/cache recorded eval "$1") | sed "s!$files!/files!g"
  chmod -R u+w "$folder"
  rm -rf "$folder"
}

check() {
  local dir=$1 name=$2 state
  NIX_CASE=$name awk 'index($0, "$ ") == 1 {on = $0 == "$ " ENVIRON["NIX_CASE"]} on' "$here/results" >"$dir/want"
  NIXEVAL_COUNTS=$dir/got.counts result "$name" >"$dir/got"
  unpack "$dir/want" "$dir/want"
  unpack "$dir/got" "$dir/got"
  state=$(state "$dir")
  echo "$state $label/$name" >>"$STATES"
  [ "$state" = ok ] || { echo "--- $state $name"; differences "$dir"; }
}

if [ "$mode" = batch ]; then
  dir=$(scratch)
  # Other batches print at the same time.
  report=$(for number; do check "$dir" "$(sed -n "${number}p" "$here/cases")"; done)
  [ -z "$report" ] || echo "$report"
  exit
fi
numbers=$(grep -nE -e "${1:-.}" "$here/cases" | grep -v ':#' | cut -d: -f1)
if [ "$mode" = record ]; then
  while IFS= read -r line; do case $line in '#'* | '') ;; *) echo "\$ $line"; result "$line" ;; esac; done <"$here/cases" >"$here/results"
  exit
fi
export STATES=${STATES:-$SCRATCH/states}
: >"$STATES"
split 4 $numbers | xargs -P "$JOBS" -L 1 "$tests/review/run.sh" batch "$bin"
verdict "$label" $(wc -w <<<"$numbers")
