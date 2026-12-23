#!/usr/bin/env bash
# run.sh record|check BIN [REGEX]   the problems that a review of 1bc7b3a6 found. BIN has the interface of nix-instantiate
# Each line of `cases` is a shell command, and `nix` is BIN. It runs in an empty folder; $files is the folder files/.
# `results` has the complete output of Nix: "$ COMMAND", "> " a line of stdout, "! " a line of stderr, "= " the exit status.
# STATES=FILE gets a line "ok|bad review/COMMAND" for each case. The differences are printed. CASES=caches has other cases.
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
here=$tests/${CASES:-review} label=${CASES:-review}
clean_env
export NIX_REMOTE=dummy:// HOME=/fake-home XDG_CONFIG_HOME=/var/empty XDG_CONFIG_DIRS=/var/empty NIX_STATE_DIR=/var/empty

nix() { timeout -k 1 20 bash -c 'exec -a nix-instantiate "$0" "$@"' "$bin" "$@"; }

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
  local folder files; folder=$(mktemp -d /tmp/tmp.XXXXXXXXXX) files=$folder/files   # A column in an error counts the letters of a path.
  echo "\$ $1"
  (
    mkdir "$folder"/{work,cache}
    cp -r "$here/files" "$folder"
    cd "$folder/work"
    export XDG_CACHE_HOME=$folder/cache
    eval "$1" >../out 2>../err </dev/null
    echo "= $?" >../code
  )
  for part in "out >" "err !"; do
    sed "s!$folder/work!/pwd!g; s!$files!/files!g; s/^/${part#* } /" "$folder/${part% *}" | sed '$a\'
  done
  cat "$folder/code"
  chmod -R u+w "$folder"
  rm -rf "$folder"
}

if [ "$mode" = batch ]; then
  # Other batches print at the same time.
  report=$(for number; do
    case=$(sed -n "${number}p" "$here/cases")
    want=$(NIX_CASE=$case awk 'index($0, "$ ") == 1 {on = $0 == "$ " ENVIRON["NIX_CASE"]} on' "$here/results")
    if difference=$(diff <(echo "$want") <(result "$case")); then echo "ok $label/$case" >>"$STATES"; else
      echo "bad $label/$case" >>"$STATES"
      printf '%s\n' "--- $case" "$(cut -c1-300 <<<"$difference" | head -"${LINES_MAX:-12}")"
    fi
  done)
  [ -z "$report" ] || echo "$report"
  exit
fi
numbers=$(grep -nE -e "${1:-.}" "$here/cases" | grep -v ':#' | cut -d: -f1)
if [ "$mode" = record ]; then
  while IFS= read -r line; do case $line in '#'* | '') ;; *) result "$line" ;; esac; done <"$here/cases" >"$here/results"
  exit
fi
export STATES=${STATES:-$(mktemp)}
: >"$STATES"
split 4 $numbers | xargs -P "$JOBS" -L 1 "$tests/review/run.sh" batch "$bin"
total=$(wc -w <<<"$numbers") bad=$(grep -c '^bad ' "$STATES")
echo "$label: $(wc -l <"$STATES") of $total cases ran, $bad different"
[ "$total" != 0 ] && [ "$(grep -c '^ok ' "$STATES")" = "$total" ]
