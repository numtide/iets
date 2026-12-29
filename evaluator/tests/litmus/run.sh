#!/usr/bin/env bash
# run.sh    asks herd7, the simulator of the memory model of ARM, whether a protocol of the threads can go wrong. Each file has one
#           protocol with the instructions of the compiled program, and `exists` is what must not happen. The same without its
#           acquires and releases has to go wrong, or the file proves nothing. HERD is the program. Default: it is built with herd.nix
set -u
cd "$(dirname "$0")" || exit 2
herd=${HERD:-$(nix-build --no-out-link herd.nix)/bin/herd7}
weaker='s/SWPAL/SWP/; s/CASAL/CAS/; s/LDAXR/LDXR/; s/STLXR/STXR/; s/LDAR/LDR/; s/STLR/STR/; s/DMB ISHLD/NOP/'
scratch=$(mktemp -d)
trap 'rm -r "$scratch"' EXIT
result() { "$herd" -variant mixed "$1" | awk '$1 == "Observation" {print $3}'; }
bad=0
for file in *.litmus; do
  sed "$weaker" "$file" >"$scratch/$file"
  own=$(result "$file") weak=$(result "$scratch/$file")
  if [ "$own/$weak" = Never/Sometimes ]; then state=ok; else state=BAD bad=1; fi
  echo "$state ${file%.litmus}: $own, and $weak without the order"
done
exit $bad
