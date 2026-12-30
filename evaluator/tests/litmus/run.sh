#!/usr/bin/env bash
# run.sh    asks herd7, the simulator of the memory model of ARM, whether a protocol of the threads can go wrong. Each file has one
#           protocol with the instructions of the compiled program, and `exists` is what must not happen. The same without its
#           acquires and releases has to go wrong, or the file proves nothing. HERD is the program. Default: it is built with herd.nix
# run.sh real    the same on the ARM processor of this computer: `litmus7` runs each protocol 8 million times. It needs a C compiler
set -u
cd "$(dirname "$0")" || exit 2
herd=${HERD:-$(nix-build --no-out-link herd.nix)/bin/herd7}
weaker='s/SWPAL/SWP/; s/CASAL/CAS/; s/LDAXR/LDXR/; s/STLXR/STXR/; s/LDAR/LDR/; s/STLR/STR/; s/DMB ISHLD/NOP/'
scratch=$(mktemp -d)
trap 'rm -r "$scratch"' EXIT
result() { "$herd" -variant mixed "$1" | awk '$1 == "Observation" {print $3}'; }
if [ "${1:-}" = real ]; then
  # `litmus7` has the words of the program with another type, and warns about it.
  result() {
    "$(dirname "$herd")/litmus7" -a "$(nproc)" -s 100000 -r "${RUNS:-20}" -ccopts -march=armv8.1-a "$1" 2>/dev/null |
      awk '$1 == "Observation" {print $3}'
  }
fi
bad=0
for file in *.litmus; do
  sed "$weaker" "$file" >"$scratch/$file"
  own=$(result "$file") weak=$(result "$scratch/$file")
  if [ "$own/$weak" = Never/Sometimes ]; then state=ok; else state=BAD bad=1; fi
  echo "$state ${file%.litmus}: $own, and $weak without the order"
done
exit $bad
