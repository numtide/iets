#!/usr/bin/env bash
# recorded.sh BIN    the recorded cases of the builtins (../crates/eval/src/cases), also their traces and warnings
# STATES=FILE gets a line "ok|bad recorded/NAME" for each file.
set -u
. "$(dirname "$0")/lib.sh"
bin=$(full_path "$1")
cases=$tests/../crates/eval/src/cases
names=$(sed -n 's|.*include_str!("../cases/\(.*\)\.txt")).*|\1|p' "$cases/../builtins/cases.rs")
clean_env
folder=$(mktemp -d)
trap 'rm -rf "$folder"' EXIT
for name in $names; do cp "$cases/$name.txt" "$folder"; done
cd "$folder" || exit 1
xargs -P "$JOBS" -I{} "$cases/run.sh" check "$bin" {}.txt <<<"$names" >all
bad=0
for name in $names; do
  if grep -q "^$name.txt: .* all equal" all; then state=ok; else
    state=bad bad=$((bad + 1))
    echo "--- $name"; head -"${LINES_MAX:-12}" "$name.txt.diff"
  fi
  echo "$state recorded/$name" >>"${STATES:-/dev/null}"
done
echo "recorded: $(awk '{sum += $2} END {print sum}' all) cases in $(wc -w <<<"$names") files, $bad files different"
[ $bad = 0 ]
