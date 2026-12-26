#!/usr/bin/env bash
# code.sh OLD.a NEW.a    whether two static libraries have the same machine code: the disassembly of all objects with its
#   relocations. The hashes and numbers in names do not count, because they follow from line numbers and paths. OUTPUT=FOLDER
#   keeps both texts. The comparison does not see a change of constants and tables, so run `quick.sh` after it.
# Needs ar and objdump, so start it with `nix develop`.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
[ $# = 2 ] || { sed -n '2,5s/^# //p' "$0"; exit 2; }
OUTPUT=${OUTPUT:-$(scratch)}
mkdir -p "$OUTPUT"

disassembly() {
  local folder
  folder=$(scratch)
  (cd "$folder" && ar x "$1" && ls -S | xargs -d '\n' -n 1 objdump -dr --no-addresses) | grep -v 'file format' |
    sed -E 's/\.L__?unnamed_[0-9]+|\.Lanon\.[0-9a-f]+\.[0-9]+/ANON/g; s/Cs[0-9A-Za-z]+_/Cs_/g
      s/\.[0-9]+(>|:|\+|-|\.|$)/\1/g; s/\.[0-9]+(>|:|\+|-|\.|$)/\1/g'
}
disassembly "$(readlink -f "$1")" >"$OUTPUT/old"
disassembly "$(readlink -f "$2")" >"$OUTPUT/new"
different=$(diff "$OUTPUT/old" "$OUTPUT/new" | grep -c '^[<>]' || true)
echo "$(wc -l <"$OUTPUT/old") and $(wc -l <"$OUTPUT/new") lines, $different are different"
[ -s "$OUTPUT/old" ] && [ "$different" = 0 ]
